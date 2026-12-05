// A browser WebSocket cannot read the 426 that refuses a mismatched protocol, so a socket that never
// opened asks `/api/runtime` which protocol the daemon speaks and reloads onto the matching bundle.

import { RUNTIME_PROTOCOL_VERSION } from "../../lib/generated/runtimeProtocol";

// Holds the daemon protocol already reloaded for, so a bundle that stays stale cannot loop.
const RELOAD_GUARD_KEY = "aoe-acp-protocol-reload";

export async function reloadOnProtocolMismatch(reload: () => void = () => window.location.reload()): Promise<void> {
  try {
    const res = await fetch("/api/runtime", { credentials: "same-origin" });
    if (!res.ok) return;
    const daemon = ((await res.json()) as { protocol_version?: unknown }).protocol_version;
    if (typeof daemon !== "number" || daemon === RUNTIME_PROTOCOL_VERSION) return;
    if (sessionStorage.getItem(RELOAD_GUARD_KEY) === String(daemon)) return;
    sessionStorage.setItem(RELOAD_GUARD_KEY, String(daemon));
    reload();
  } catch {
    // Daemon unreachable or storage unavailable: the ordinary reconnect backoff continues.
  }
}

export function clearProtocolReloadGuard(): void {
  try {
    sessionStorage.removeItem(RELOAD_GUARD_KEY);
  } catch {
    // Storage unavailable.
  }
}
