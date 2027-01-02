import { isServerDown, noteAuthRejection, setAuthLockout } from "./connectionState";
import { getOrCreateDeviceBindingSecret } from "./deviceBinding";
import { newRandomId } from "./randomId";
import { isSentOnce, pauseMs, READ_RETRY_PAUSE_MS, RESUME_RETRY_WINDOW_MS } from "./readRetry";
import { reportError } from "./toastBus";
import { clearToken, getToken, saveToken } from "./token";

const LIFECYCLE_NETWORK_TOAST_SUPPRESS_MS = 2_000;

/** The token was rejected or is missing; App shows the token entry page. */
export const TOKEN_EXPIRED_EVENT = "aoe:token-expired";

/** The token is valid but the login session is missing; App shows LoginPage without clearing the token. */
export const LOGIN_REQUIRED_EVENT = "aoe:login-required";

/** A sensitive route needs a fresh passphrase (`403 elevation_required`). */
export const ELEVATION_REQUIRED_EVENT = "aoe:elevation-required";

/** The passphrase was just confirmed, so what asked for it can go on. */
export const ELEVATION_CONFIRMED_EVENT = "aoe:elevation-confirmed";

/** Classify a 401 body without consuming it. Null for another status, or a body that was cut off. */
export async function classifyAuthError(res: Response): Promise<"login_required" | "unauthorized" | null> {
  if (res.status !== 401) return null;
  let body: string;
  try {
    body = await res.clone().text();
  } catch {
    // Showing LoginPage aborts the dashboard's reads; an unread reason must not count as a dead token.
    return null;
  }
  try {
    const data = JSON.parse(body) as { error?: unknown } | null;
    if (data?.error === "login_required" || data?.error === "unauthorized") return data.error;
  } catch {
    // Not JSON: something in between answered, and the token may be fine.
  }
  return null;
}

/** A 401 from a login attempt means a wrong passphrase, not a stale token, so it must not fire `TOKEN_EXPIRED_EVENT`. */
export function isLoginAttemptPath(path: string): boolean {
  return (
    path === "/api/login" ||
    path === "/api/login/elevate" ||
    path === "/api/login/passkey/start" ||
    path === "/api/login/passkey/finish"
  );
}

/** GETs whose failure Home, /suggestions, the plugin views, the server settings banner, Notifications and Speech show
 *  themselves; the sidebar group just hides. */
// `/api/sessions` is the poll that raises the Daemon unreachable banner, so its own failure is that banner.
const SELF_REPORTED = new Set([
  "/api/sessions",
  "/api/about",
  "/api/suggestions",
  "/api/plugins/discover",
  "/api/push/vapid-public-key",
  "/api/speech/models",
  "/api/speech/words",
  "/api/speech/suggestions",
]);

/** The palette says itself that a plugin's page gave no answer. The address also holds what was typed. */
const PAGE_SEARCH = /^\/api\/plugins\/[^/]+\/pages\/[^/]+\/search$/;

/** A tool's image, audio or file says itself on its card that it didn't load. */
const TOOL_MEDIA = /^\/api\/sessions\/[^/]+\/acp\/media\//;

/** Actions whose every caller says itself what failed, so the general message would be a second one. A restart
 *  that stops the Daemon fails its own request, and the banner shows a refusal. */
const SELF_REPORTED_ACTIONS =
  /^\/api\/(sessions\/[^/]+\/(pin|snooze|stop|ignored|hidden|reclaim-ownership|acp\/prompt|acp\/approvals\/[^/]+|queue\/[^/]+(\/keep)?)|groups\/hide|daemon\/restart|push\/(subscribe|unsubscribe|test)|speech(\/(transcriptions|words|suggestions))?)$/;

/** Install a global fetch wrapper (idempotent) that attaches same-origin auth headers (iOS PWA relaunch drops `?token=`), adopts rotated `X-Aoe-Token`, routes 401/403 auth failures, and toasts 5xx and network failures. 4xx stays silent since many endpoints use it for validation. */
export function installFetchErrorToasts(): void {
  if ((window as unknown as { __aoeFetchPatched?: boolean }).__aoeFetchPatched) {
    return;
  }
  (window as unknown as { __aoeFetchPatched?: boolean }).__aoeFetchPatched = true;
  installPageLifecycleTracking();

  const original = window.fetch.bind(window);

  window.fetch = async (input, init) => {
    const rawUrl = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const path = toPath(rawUrl).split("?")[0]!;
    const isApi = path.startsWith("/api/");
    const sameOrigin = isSameOrigin(rawUrl);
    const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
    const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
    const login = signIns;
    const isPageSearch = method === "GET" && PAGE_SEARCH.test(path);
    const isToolMedia = method === "GET" && TOOL_MEDIA.test(path);
    const isSelfReported =
      isPageSearch || isToolMedia || (method === "GET" ? SELF_REPORTED.has(path) : SELF_REPORTED_ACTIONS.test(path));
    const toastFailures = isApi && !isSelfReported;

    // `init.headers` replaces a Request's own headers, as in fetch.
    const baseHeaders = init?.headers ?? (input instanceof Request ? input.headers : undefined);
    // Snapshot now: the caller may mutate a pending Request's headers.
    const sent = new Headers(baseHeaders);
    // A 401 or a rotation answers the token the request carried, not one saved while it was in flight.
    // A caller's own Authorization is not the stored token, so it neither clears nor rotates it.
    const ownAuth = sent.has("Authorization");
    const sentToken = sameOrigin && !ownAuth ? getToken() : null;
    // X-Request-Id correlates a devtools entry with the backend `http.request` span.
    let patchedInit = attachAuthHeader(sameOrigin, sentToken, init, baseHeaders);
    if (sameOrigin && isApi) {
      try {
        const requestId = newRandomId();
        const h = new Headers(patchedInit?.headers ?? baseHeaders);
        if (!h.has("X-Request-Id")) {
          h.set("X-Request-Id", requestId);
        }
        patchedInit = { ...(patchedInit ?? init ?? {}), headers: h };
      } catch {
        // Without a request id the middleware generates one.
      }
    }

    // One cut connection is not worth a message, so a read goes out once more; a write could act twice. Soon after
    // the page returns it waits for the network first, and stays quiet as its first failure would have.
    let quiet = false;
    const gaveUp = (err: unknown) =>
      signal?.aborted || (err instanceof DOMException && (err.name === "AbortError" || err.name === "TimeoutError"));
    const send = async () => {
      try {
        return await original(input, patchedInit);
      } catch (err) {
        if (method !== "GET" || !sameOrigin || !(toastFailures || isPageSearch || isToolMedia) || isSentOnce(init))
          throw err;
        if (gaveUp(err) || !mayReachServer()) throw err;
        quiet = isPageLifecycleNetworkGlitch();
        if (Date.now() - lastPageLifecycleChangeAt < RESUME_RETRY_WINDOW_MS) await pauseMs(READ_RETRY_PAUSE_MS, signal);
        if (!mayReachServer()) throw err;
        return original(input, patchedInit);
      }
    };

    try {
      const res = await send();
      if (sameOrigin) {
        // The header names the token current when the response was built, so a slow
        // response must not overwrite one saved since.
        const rotated = res.headers.get("x-aoe-token");
        if (rotated && !ownAuth && getToken() === sentToken) saveToken(rotated);
      }
      if (isApi && res.ok) setAuthLockout(null);
      if (res.status === 401 && isApi) {
        const authError = await classifyAuthError(res);
        if (authError) noteAuthRejection(signal);
        // The answer to a read from before a sign-in says nothing about the new login.
        if (authError === "login_required" && login === signIns) {
          handleLoginRequired();
        } else if (authError === "unauthorized" && !isLoginAttemptPath(path) && !ownAuth && getToken() === sentToken) {
          // A generic 401 outside login attempts means the token is dead.
          handleTokenAuthFailure();
        }
      }
      if (res.status === 429 && isApi) {
        let payload: { error?: unknown; message?: unknown } | null = null;
        try {
          payload = (await res.clone().json()) as { error?: unknown; message?: unknown } | null;
        } catch {
          // Body not JSON; only a `rate_limited` payload identifies an auth lockout.
        }
        const retryHeader = res.headers.get("retry-after");
        const retryAfterSecs = retryHeader && /^\d+$/.test(retryHeader.trim()) ? Number(retryHeader.trim()) : null;
        if (payload?.error === "rate_limited") {
          noteAuthRejection(signal);
          const fallback =
            retryAfterSecs !== null
              ? `Too many failed attempts. Try again in ${retryAfterSecs} seconds.`
              : "Too many failed attempts. Try again later.";
          const message = typeof payload.message === "string" && payload.message.trim() ? payload.message : fallback;
          setAuthLockout({ message, retryAfterSecs });
        }
      }
      if (res.status === 403 && isApi) {
        try {
          const data = (await res.clone().json()) as { error?: unknown };
          if (data && data.error === "elevation_required") {
            window.dispatchEvent(new CustomEvent(ELEVATION_REQUIRED_EVENT));
          }
        } catch {
          // Body not JSON; ignore.
        }
      }
      if (toastFailures && res.status >= 500 && !isServerDown()) {
        reportError(`Server error ${res.status} from ${path}`);
      }
      return res;
    } catch (err) {
      if (gaveUp(err)) throw err;
      if (toastFailures && mayReachServer() && !quiet && !isPageLifecycleNetworkGlitch()) {
        reportError(`Network error contacting ${path}. Check your connection.`);
      }
      throw err;
    }
  };
}

/** The DisconnectBanner covers a known-down server and a device with no network. */
const mayReachServer = () => !isServerDown() && navigator.onLine !== false;

// A plain 401 means the session is gone (bound devices auth by cookie), so clear any stale token. Deduped.
let tokenExpiredDispatched = false;
function handleTokenAuthFailure(): void {
  clearToken();
  if (tokenExpiredDispatched) return;
  tokenExpiredDispatched = true;
  window.dispatchEvent(new CustomEvent(TOKEN_EXPIRED_EVENT));
}

// The token is fine; only the second factor is missing. Deduped.
let loginRequiredDispatched = false;
function handleLoginRequired(): void {
  if (loginRequiredDispatched) return;
  loginRequiredDispatched = true;
  window.dispatchEvent(new CustomEvent(LOGIN_REQUIRED_EVENT));
}

let lastPageLifecycleChangeAt = 0;
let lifecycleTrackingInstalled = false;

function installPageLifecycleTracking(): void {
  if (lifecycleTrackingInstalled) return;
  lifecycleTrackingInstalled = true;
  const mark = () => {
    lastPageLifecycleChangeAt = Date.now();
  };
  document.addEventListener("visibilitychange", mark);
  window.addEventListener("pagehide", mark);
  window.addEventListener("pageshow", mark);
  window.addEventListener("blur", mark);
  window.addEventListener("focus", mark);
}

function isPageLifecycleNetworkGlitch(): boolean {
  if (document.visibilityState === "hidden") return true;
  return lastPageLifecycleChangeAt > 0 && Date.now() - lastPageLifecycleChangeAt < LIFECYCLE_NETWORK_TOAST_SUPPRESS_MS;
}

let signIns = 0;

/** A new login session began: a refusal of a read sent before it no longer counts, and the dedupe is re-armed. */
export function noteSignIn(): void {
  signIns += 1;
  resetTokenExpired();
}

/** Re-arm the dedupe after re-authentication. */
export function resetTokenExpired(): void {
  tokenExpiredDispatched = false;
  loginRequiredDispatched = false;
}

// Skips cross-origin URLs so credentials never leak off-site.
function attachAuthHeader(
  sameOrigin: boolean,
  token: string | null,
  init: RequestInit | undefined,
  baseHeaders: HeadersInit | undefined,
): RequestInit | undefined {
  if (!sameOrigin) return init;
  let bindingSecret: string | null = null;
  try {
    bindingSecret = getOrCreateDeviceBindingSecret();
  } catch {
    // Storage or crypto unavailable; leave the header off so the server reports it.
  }
  if (!token && !bindingSecret) return init;

  const headers = new Headers(baseHeaders);
  if (token && !headers.has("Authorization")) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  if (bindingSecret && !headers.has("X-Aoe-Device-Binding")) {
    headers.set("X-Aoe-Device-Binding", bindingSecret);
  }
  return { ...(init ?? {}), headers };
}

function isSameOrigin(url: string): boolean {
  if (url.startsWith("/")) return true;
  try {
    return new URL(url, window.location.origin).origin === window.location.origin;
  } catch {
    return false;
  }
}

function toPath(url: string): string {
  if (url.startsWith("/")) return url;
  try {
    return new URL(url, window.location.origin).pathname;
  } catch {
    return url;
  }
}
