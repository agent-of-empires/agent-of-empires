// Custom events for navigation requested from outside the router's render
// tree (toasts, plugin links). App listens on both and calls its router's
// `navigate`.

import { clearFileDrafts } from "./fileEditGuard";
import { focusSessionOfUrl } from "./focusMode";
import { isIOS, isNativeApp } from "./platform";

export const OPEN_SESSION_EVENT = "aoe-open-session";

/** `path`, when given, overrides the default `/session/<id>` route (e.g. a
 *  plugin link's own query string or hash), but must still resolve to `sessionId`'s route. */
export function requestOpenSession(sessionId: string, path?: string): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(new CustomEvent(OPEN_SESSION_EVENT, { detail: { sessionId, path } }));
}

/** The URL of a focus-mode window. `public/sw.js` parses the same shape from client URLs. */
export function focusSessionPath(sessionId: string): string {
  return `/session/${encodeURIComponent(sessionId)}?focus=1`;
}

/** Opens `sessionId` in focus mode in a new window, leaving this one as it is. Without `noopener` the new window
 *  would copy this one's sessionStorage and clear its plugin sort marker. */
export function openFocusWindow(sessionId: string): void {
  if (typeof window === "undefined") return;
  window.open(focusSessionPath(sessionId), "_blank", "noopener");
}

/** Opens `sessionId`'s normal session page in a new tab, leaving this one as it is. */
export function openSessionTab(sessionId: string): void {
  if (typeof window === "undefined") return;
  window.open(`/session/${encodeURIComponent(sessionId)}`, "_blank", "noopener");
}

/** Turns this window into a focus window on `sessionId`. */
export function enterFocusWindow(sessionId: string): void {
  replaceDocument(focusSessionPath(sessionId));
}

/** Neither the phone app's web view nor a browser on iOS (WebKit bug 219102) asks when a `beforeunload` listener objects,
 *  so ask here. */
function mayUnload(): boolean {
  if (!isNativeApp() && !isIOS()) return true;
  const leaving = new Event("beforeunload", { cancelable: true });
  window.dispatchEvent(leaving);
  if (!leaving.defaultPrevented) return true;
  if (!window.confirm("Discard unsaved changes?")) return false;
  clearFileDrafts();
  return true;
}

/** Loads `path` as a new document in place of the current history entry. Unlike a router navigation, this updates
 *  the URL the service worker sees for this window (`Client.url`). */
export function replaceDocument(path: string): void {
  if (typeof window === "undefined" || !mayUnload()) return;
  window.location.replace(path);
}

/** Loads the current URL as a new document. `replaceDocument` to that same URL would only scroll to its fragment when
 *  it has one. */
export function reloadDocument(): void {
  if (typeof window === "undefined" || !mayUnload()) return;
  window.location.reload();
}

/** The focus session of the URL this document loaded with, which is the one the service worker sees for the window
 *  (`Client.url`), whatever history changes followed. */
export function loadedFocusSessionId(): string | null {
  if (typeof window === "undefined") return null;
  const [navigation] = performance.getEntriesByType?.("navigation") ?? [];
  return focusSessionOfUrl(navigation?.name || window.location.href);
}

export function currentPath(): string {
  const { pathname, search, hash } = window.location;
  return pathname + search + hash;
}

export const NAVIGATE_EVENT = "aoe-navigate";

/** `path` must already be same-origin relative (see `isInternalHref`/`toInternalPath`). */
export function requestNavigate(path: string): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(new CustomEvent(NAVIGATE_EVENT, { detail: { path } }));
}
