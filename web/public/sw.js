// Service worker: PWA installability, an offline shell, and Web Push.
//
// Offline shell: without one, an installed app with no network shows a blank page. Navigations go to the network
// and keep the last good index.html; offline they get it back, so the app loads and says it cannot reach the
// Daemon, or failing that a small page with Retry. Hashed `/assets/*` files are immutable, so they are served from
// the cache once fetched. Nothing is precached: an earlier version precached paths that no longer existed and set
// off bursts of failing requests. API and WebSocket traffic never touches the cache.

const SHELL_CACHE = "aoe-shell-v1";
const ASSET_CACHE = "aoe-assets-v1";
const KEEP = new Set([SHELL_CACHE, ASSET_CACHE]);
const SHELL_KEY = "/index.html";
// Hashed assets pile up across releases; keep the newest this many.
const MAX_ASSETS = 150;

self.addEventListener("install", () => {
  self.skipWaiting();
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => !KEEP.has(k)).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

const OFFLINE_PAGE = `<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="theme-color" content="#1f1f1f"><title>Agent of Empires: offline</title>
<style>html,body{height:100%;margin:0;background:var(--color-surface-900,#1f1f1f);color:var(--color-text-primary,#e5e5e5);font:16px/1.5 system-ui,-apple-system,sans-serif}
main{min-height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:12px;padding:24px;text-align:center}
h1{font-size:20px;margin:0}p{margin:0;color:var(--color-text-muted,#a3a3a3);max-width:22rem}
button{margin-top:8px;height:44px;padding:0 24px;border:0;border-radius:10px;background:#f59e0b;color:#1f1f1f;font:600 15px system-ui,sans-serif}
#top-edge{position:fixed;inset:0 0 auto;height:12px;pointer-events:none;background-color:var(--color-surface-900,#1f1f1f);-webkit-background-clip:text;background-clip:text}</style>
<script>try{const t=JSON.parse(localStorage.getItem("aoe-resolved-theme")),v=t.web.cssVars,r=document.documentElement;
for(const k in v)r.style.setProperty(k,v[k]);r.style.colorScheme=t.appearance;
document.querySelector('meta[name="theme-color"]').content=v["--color-surface-900"]||"#1f1f1f"}catch{}</script>
</head><body><div id="top-edge" aria-hidden="true"></div><main><h1>Can't reach Agent of Empires</h1>
<p>This device is offline or the Daemon is not answering. Your sessions keep running.</p>
<button onclick="location.reload()">Try again</button></main>
<script>addEventListener("online",()=>location.reload())</script></body></html>`;

async function trimAssets(cache) {
  const keys = await cache.keys();
  await Promise.all(keys.slice(0, Math.max(0, keys.length - MAX_ASSETS)).map((k) => cache.delete(k)));
}

async function navigate(request) {
  try {
    const response = await fetch(request);
    if (response.ok && (response.headers.get("content-type") || "").includes("text/html")) {
      const copy = response.clone();
      caches
        .open(SHELL_CACHE)
        .then((cache) => cache.put(SHELL_KEY, copy))
        .catch(() => {});
    }
    return response;
  } catch {
    const shell = await caches.match(SHELL_KEY, { cacheName: SHELL_CACHE }).catch(() => undefined);
    return shell || new Response(OFFLINE_PAGE, { headers: { "content-type": "text/html; charset=utf-8" } });
  }
}

// Caching is best effort: a quota error or unusable Cache Storage must not fail an asset the network served.
async function asset(request) {
  const cache = await caches.open(ASSET_CACHE).catch(() => null);
  const hit = cache && (await cache.match(request).catch(() => undefined));
  if (hit) return hit;
  const response = await fetch(request);
  if (cache && response.ok) {
    cache
      .put(request, response.clone())
      .then(() => trimAssets(cache))
      .catch(() => {});
  }
  return response;
}

self.addEventListener("fetch", (e) => {
  const { request } = e;
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (request.mode === "navigate") {
    // Only the app's own pages are its shell: a plugin page or other HTML under /api/ is not.
    if (request.destination === "document" && !url.pathname.startsWith("/api/")) e.respondWith(navigate(request));
  } else if (url.pathname.startsWith("/assets/")) {
    e.respondWith(asset(request));
  }
});

// Web Push receiver. The server POSTs an AES-128-GCM encrypted payload
// to the browser's push endpoint; the browser decrypts it and fires
// this event with the plaintext JSON. Shape:
//   { title, body, url, tag, session_id }
// renotify:true on showNotification is required for iOS to re-buzz the
// lock screen when a notification with a matching tag is already present.
//
// Focused-client suppression: when a PWA window is visible and focused, the
// payload goes to it as an in-app toast instead of an OS notification. Not on
// Apple's push service: WebKit revokes the subscription after a few pushes that
// show no notification, so those always show one. The server likewise never
// sends silent "clear" pushes to Apple endpoints. A plugin can also ask for no
// toast (`toast: false`), which shows the OS notification instead.
// Per-tag high-water mark of the latest seq we've shown or cleared. Lets an
// out-of-order older notify (delivered AFTER a newer clear) be dropped instead
// of resurrecting a handled request's notification: getNotifications only sees
// what is open right now, so a clear cannot close a notify that has not arrived
// yet. See #2491.
// ponytail: in-memory only, lost if the browser terminates the worker between
// pushes; reordering only matters when pushes are near-simultaneous (the worker
// stays warm), so IndexedDB persistence would buy a moot window.
const seqHighWater = new Map();
function isStaleSeq(tag, seq) {
  if (seq == null || !tag) return false;
  const hw = seqHighWater.get(tag);
  return hw != null && seq < hw;
}
function recordSeq(tag, seq) {
  if (seq == null || !tag) return;
  const hw = seqHighWater.get(tag);
  if (hw == null || seq > hw) seqHighWater.set(tag, seq);
}

// The session a focus-mode window is limited to (`/session/<id>?focus=1`), or null for a regular window. `client.url`
// is the URL the document loaded with, so entering and leaving focus mode must load a new document. Mirrors
// `focusSessionOfUrl` in `src/lib/focusMode.ts`, which reads the path as the app's router does.
function focusSessionOf(client) {
  let url;
  try {
    url = new URL(client.url);
  } catch {
    return null;
  }
  return url.searchParams.get("focus") === "1" ? routedSessionOfPath(url.pathname) : null;
}

function routedSessionOfPath(pathname) {
  let decoded;
  try {
    decoded = pathname
      .split("/")
      .map((segment) => decodeURIComponent(segment).replace(/\//g, "%2F"))
      .join("/");
  } catch {
    decoded = pathname;
  }
  const match = /^\/session\/([^/]+)\/*$/i.exec(decoded);
  return match ? match[1].replace(/%2F/g, "/") : null;
}

function sessionOfUrl(target) {
  try {
    const match = /^\/session\/([^/]+)/.exec(new URL(target, self.location.origin).pathname);
    return match ? decodeURIComponent(match[1]) : null;
  } catch {
    return null;
  }
}

// Unknown counts as Apple: a needless OS notification beats a revoked subscription.
async function mustShowNotification() {
  try {
    const sub = await self.registration.pushManager.getSubscription();
    if (!sub) return true;
    const host = new URL(sub.endpoint).hostname;
    return host === "push.apple.com" || host.endsWith(".push.apple.com");
  } catch {
    return true;
  }
}

// Two notifications about one item share a link, and a plugin page moves on without changing the address. With the seq
// in it, the address is never one that a window already has, so each tap loads the link. A declarative payload
// carries it already.
function tapUrl({ url, seq }) {
  if (!url) return "/";
  if (seq == null || !url.includes("?link=")) return url;
  try {
    if (new URL(url, self.location.origin).searchParams.has("push")) return url;
  } catch {
    /* a URL the parser rejects is passed on as it came */
  }
  return `${url}&push=${seq}`;
}

// WebKit 18.4+ may show a declarative payload itself and open its `navigate` URL without running this handler. A
// registered worker can still receive the payload, and older engines deliver it here, so put it back into the shape
// below reads.
function readable(payload) {
  if (!payload || payload.web_push !== 8030 || !payload.notification) return payload;
  const n = payload.notification;
  const data = n.data || {};
  return {
    title: n.title,
    body: n.body || "",
    url: n.navigate || "/",
    tag: n.tag,
    seq: data.seq,
    session_id: data.session_id || "",
    toast: data.toast,
  };
}

// Apple revokes after silent pushes, so there a stale notice is shown under its own tag, keeping the newer one, and
// closed at once.
async function handleStale(tag, title) {
  if (!(await mustShowNotification())) return;
  const staleTag = `${tag}:stale`;
  await self.registration.showNotification(title, { tag: staleTag, silent: true });
  try {
    for (const n of await self.registration.getNotifications({ tag: staleTag })) n.close();
  } catch {
    /* getNotifications may be unsupported; the notice then stays until dismissed */
  }
}

self.addEventListener("push", (event) => {
  let payload = {};
  if (event.data) {
    try {
      payload = event.data.json();
    } catch {
      payload = { title: "Agent of Empires", body: event.data.text() };
    }
  }
  payload = readable(payload);
  // Retract path: a "clear" push closes a previously shown approval or
  // question notification once that request was handled on another device,
  // so a backgrounded phone or second computer stops showing a stale alert.
  // It shows nothing (the request is gone) and is NOT focus-gated. The seq
  // guard skips closing a NEWER notification when a clear for an earlier
  // request under the same tag is delivered out of order. See #2491.
  if (payload.kind === "clear") {
    const tag = payload.tag;
    // Record the clear's seq even when getNotifications is unsupported, so a
    // later older notify for this tag is dropped rather than shown.
    recordSeq(tag, payload.seq);
    event.waitUntil(
      (async () => {
        if (!tag || !self.registration.getNotifications) return;
        try {
          const existing = await self.registration.getNotifications({ tag });
          for (const n of existing) {
            const nseq = n.data && n.data.seq;
            if (nseq == null || payload.seq == null || nseq <= payload.seq) {
              n.close();
            }
          }
        } catch {
          /* getNotifications may be unsupported or throw; never fail the push */
        }
      })(),
    );
    return;
  }

  const tag = payload.tag || "aoe";
  const title = payload.title || "Agent of Empires";
  recordSeq(tag, payload.seq);

  // Inline response buttons (approval allow/deny, a two-option question, plugin replies). The
  // token stays in data so a click can resolve it without opening the dashboard. Show either the
  // whole set or none: with more than the browser's Notification.maxActions, the rest would be
  // silently dropped, so fall back to tap-to-open.
  const actions = Array.isArray(payload.actions) ? payload.actions : [];
  const maxActions =
    typeof Notification !== "undefined" && Number.isInteger(Notification.maxActions)
      ? Notification.maxActions
      : actions.length;
  const shownActions = actions.length <= maxActions ? actions : [];
  // Own data properties: ids like __proto__, constructor or toString must not hit the prototype.
  const actionTokens = {};
  const actionInputs = {};
  const keep = (map, key, value) =>
    Object.defineProperty(map, key, { value, enumerable: true, writable: true, configurable: true });
  for (const action of shownActions) {
    if (action && typeof action.action === "string" && action.action && action.token) {
      keep(actionTokens, action.action, action.token);
      if (action.input === true) keep(actionInputs, action.action, true);
    }
  }
  const options = {
    body: payload.body || "",
    tag,
    renotify: true,
    // Store tag + seq so a later "clear" push can match this notification
    // and the seq guard can avoid closing it if a newer one supersedes it.
    data: {
      url: tapUrl(payload),
      tag: payload.tag,
      seq: payload.seq,
      actions: actionTokens,
      inputs: actionInputs,
    },
    icon: "/icon-192.png",
    badge: "/icon-192.png",
  };
  if (shownActions.length) {
    options.actions = shownActions.map((action) => ({ action: action.action, title: action.title }));
  }

  event.waitUntil(
    (async () => {
      const clientList = await self.clients.matchAll({
        type: "window",
        includeUncontrolled: true,
      });
      const focused = clientList.find((c) => c.visibilityState === "visible" && c.focused);
      // A focus-mode window only takes pushes about its own session; others still reach the OS.
      const focusSession = focused ? focusSessionOf(focused) : null;
      const inScope = !focusSession || focusSession === payload.session_id;
      const apple = await mustShowNotification();
      const toast = focused && inScope && !apple && payload.toast !== false;
      // Drop a notify older than a clear or notify seen for this tag. Checked last: the newer one may come in while
      // this one waits above.
      if (isStaleSeq(tag, payload.seq)) return handleStale(tag, title);
      if (toast) {
        try {
          focused.postMessage({ type: "aoe-push", payload });
        } catch {
          /* ignore */
        }
        return;
      }
      // iOS can bring an open app forward without firing notificationclick (WebKit bug 268797), which loses the link.
      // With `navigate`, WebKit 18.4 and later opens the URL itself.
      if (apple) options.navigate = options.data.url;
      await self.registration.showNotification(title, options);
    })(),
  );
});

// Tap-to-open, where the system does not open `navigate` itself. Look for an existing PWA window first so we focus it
// (and navigate if needed) rather than opening a second instance. A focus-mode
// window already showing the session is focused as is; other focus windows
// are never navigated away from their session.
async function openTarget(target) {
  const targetSession = sessionOfUrl(target);
  let windows = [];
  try {
    const clientList = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    windows = clientList.filter((c) => "focus" in c);
  } catch (err) {
    console.error("aoe sw: notificationclick matchAll failed", err);
  }
  const focusWindow = targetSession && windows.find((c) => focusSessionOf(c) === targetSession);
  const candidates = focusWindow ? [focusWindow] : windows.filter((c) => !focusSessionOf(c));
  for (const client of candidates) {
    let toFocus = client;
    if (client !== focusWindow && client.url !== target && "navigate" in client) {
      try {
        // navigate() resolves with the window's new WindowClient; focus that one, not the stale object.
        toFocus = (await client.navigate(target)) || client;
      } catch (err) {
        console.error("aoe sw: notificationclick navigate failed", err);
        continue; // Not controlled by this worker, or still starting: try the next window.
      }
    }
    // focus() spends the click's single window-interaction allowance, so a failure here ends the handler.
    try {
      await toFocus.focus();
    } catch (err) {
      console.error("aoe sw: notificationclick focus failed", err);
    }
    return;
  }
  try {
    if (self.clients.openWindow) await self.clients.openWindow(target);
  } catch (err) {
    console.error("aoe sw: notificationclick openWindow failed", err);
  }
}

// The click's window interaction token expires ~10s after the last waitUntil, so the
// POST gets a bounded wait; past that the session opens and the dashboard shows the
// outcome, whatever the daemon ended up doing with the request.
const ACTION_TIMEOUT_MS = 4000;

// ACP pushes link to the dashboard session route (/session/<id>). Older payloads may carry
// the ACP API path (/sessions/<id>/acp); taps and action failures map it to the dashboard
// page so the user lands on the session.
function dashboardSessionUrl(target) {
  try {
    const url = new URL(target, self.location.origin);
    const match = /^\/sessions\/([^/]+)\/acp\/*$/i.exec(url.pathname);
    if (!match) return target;
    url.pathname = `/session/${match[1]}`;
    return url.href;
  } catch {
    return target;
  }
}

// A button press resolves the approval or answer through the daemon, using the
// signed token the notification carried. Only a refusal opens the session, so a
// tap that already answered the agent does not steal focus.
async function resolveAction(token, target) {
  let resolved = false;
  const Controller = typeof AbortController !== "undefined" ? AbortController : null;
  const controller = Controller ? new Controller() : { signal: undefined, abort() {} };
  const stalled = new Promise((resolve) => {
    setTimeout(() => {
      controller.abort();
      resolve(null);
    }, ACTION_TIMEOUT_MS);
  });
  try {
    const response = await Promise.race([
      fetch("/api/push/action", {
        method: "POST",
        credentials: "include",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ token }),
        signal: controller.signal,
      }),
      stalled,
    ]);
    // Only a tagged gone-target means another device already resolved it. A bare 404
    // (push disabled, daemon restarted) answered nothing, so it falls back like a refusal.
    const goneTarget =
      response &&
      response.status === 404 &&
      response.headers &&
      response.headers.get("aoe-error-code") === "pending_target_gone";
    resolved = Boolean(response && (response.ok || goneTarget));
  } catch {
    resolved = false;
  }
  if (!resolved) await openTarget(dashboardSessionUrl(target));
}

self.addEventListener("notificationclick", (event) => {
  const data = event.notification.data || {};
  event.notification.close();
  const target = data.url || "/";
  const own = (map, key) => !!map && Object.prototype.hasOwnProperty.call(map, key);
  const token = event.action && own(data.actions, event.action) ? data.actions[event.action] : undefined;
  if (token) {
    // Browsers have no field in a notification action, so typed text needs the page.
    if (own(data.inputs, event.action) && data.inputs[event.action] === true) {
      event.waitUntil(openTarget(dashboardSessionUrl(target)));
      return;
    }
    event.waitUntil(resolveAction(token, target));
    return;
  }
  event.waitUntil(openTarget(dashboardSessionUrl(target)));
});
