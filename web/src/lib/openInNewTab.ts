import { isNativeApp } from "./platform";

/** Opens the web address `url` in a new tab cut off from the dashboard. False when it did not open: the user then gets the link. */
export function openWebTab(url: string): boolean {
  // The phone app opens an address of this server over the page, and can ask about unsaved changes first. It can't tell
  // whether it did.
  if (isNativeApp() && new URL(url, window.location.href).origin === window.location.origin) return false;
  // Not `noopener`: with it window.open returns null even when the tab opens, hiding a blocked tab.
  const tab = window.open(url, "_blank");
  if (tab) tab.opener = null;
  // The phone app has no tabs: it hands a web address to the phone's browser, ignores other schemes, and returns null for both.
  return !!tab || (isNativeApp() && /^https?:/i.test(url));
}

/** `status` is the HTTP status of a refused fetch; it is absent for a network error. */
export type OpenResult = { ok: true } | { ok: false; status?: number };

// Firefox can cancel a download whose blob URL is revoked in the same task as the click.
const REVOKE_DOWNLOAD_URL_MS = 40_000;

// Open a same-origin file through the token-injecting fetch, since a bare navigation lacks the Authorization header. The blob URL is left to the new tab.
export async function openInNewTab(url: string, downloadName?: string, forceDownload = false): Promise<OpenResult> {
  // A file that the server doesn't have yet. The content policy refuses to fetch it.
  if (url.startsWith("data:")) {
    save(url, downloadName ?? "attachment");
    return { ok: true };
  }
  // Open synchronously while the click's activation is live, or the popup is blocked. `noopener` would make window.open return null.
  const tab = window.open("about:blank", "_blank");
  try {
    const r = await fetch(url);
    if (!r.ok) {
      tab?.close();
      return { ok: false, status: r.status };
    }
    const blob = await r.blob();
    const objectUrl = URL.createObjectURL(blob);
    // A blob URL drops Content-Disposition, so save an attachment here under its own name instead of an anonymous blob.
    // The phone app, which has no tabs, saves every file.
    if (forceDownload || isNativeApp() || r.headers.get("Content-Disposition")?.startsWith("attachment")) {
      tab?.close();
      save(objectUrl, downloadName ?? lastPathSegment(url));
      setTimeout(() => URL.revokeObjectURL(objectUrl), REVOKE_DOWNLOAD_URL_MS);
      return { ok: true };
    }
    if (tab) {
      tab.location.href = objectUrl;
    } else {
      // Popup blocked anyway; last-resort direct open.
      window.open(objectUrl, "_blank", "noopener,noreferrer");
    }
    return { ok: true };
  } catch {
    // A failed open is non-destructive.
    tab?.close();
    return { ok: false };
  }
}

function save(url: string, name: string) {
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
}

function lastPathSegment(url: string): string {
  const path = url.split(/[?#]/, 1)[0] ?? "";
  return decodeURIComponent(path.slice(path.lastIndexOf("/") + 1));
}
