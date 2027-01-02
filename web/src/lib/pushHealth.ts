// Web Push health: whether a device that asked for notifications still gets them.

import { isIOS } from "./platform";
import { inPhoneApp } from "./pushDevice";
import { safeGetItem, safeSetItem } from "./safeStorage";

export type PushHealth =
  | "unknown"
  | "not-wanted"
  | "healthy"
  // Wanted, but the browser holds no subscription (WebKit revokes after silent pushes).
  | "revoked"
  // The subscription is bound to a VAPID key the server no longer signs with.
  | "key-mismatch"
  // The server lost or re-owned the subscription; re-posting it fixes this silently.
  | "server-forgot"
  | "permission-denied"
  // The push service refused the most recent send for this subscription.
  | "delivery-failed";

/** What `/api/push/status` reports about one subscription. */
export interface ServerSubscriptionStatus {
  registered: boolean;
  /** Whether the server bound this row to the login that registered it; older rows are not. */
  session_bound?: boolean;
  /** The public key the server encrypts with, when the row is this caller's. */
  p256dh?: string | null;
  /** Whether the row says that the device takes messages that show nothing. */
  silent?: boolean | null;
  owned: boolean;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_failure: string | null;
}

export interface PushHealthInput {
  wanted: boolean;
  permission: NotificationPermission;
  subscribed: boolean;
  /** Null when the browser does not expose the subscription's key. */
  keyMatches: boolean | null;
  server: ServerSubscriptionStatus | null;
}

// Transient failures (timeouts, 429, 5xx) are not worth alarming the user over.
const PERMANENT_FAILURES = new Set(["gone", "key-mismatch", "rejected"]);

function lastSendFailed(s: ServerSubscriptionStatus): boolean {
  if (!s.last_failure || !PERMANENT_FAILURES.has(s.last_failure) || !s.last_failure_at) return false;
  return failureIsNewerThanSuccess(s.last_failure_at, s.last_success_at);
}

function failureIsNewerThanSuccess(failureAt: string, successAt: string | null): boolean {
  return !successAt || Date.parse(failureAt) > Date.parse(successAt);
}

/** Whether the push service gave this address up after its last success. Only new keys bring it back. */
export function isRetired(server: ServerSubscriptionStatus | null): boolean {
  return (
    (server?.last_failure === "gone" || server?.last_failure === "key-mismatch") &&
    !!server.last_failure_at &&
    failureIsNewerThanSuccess(server.last_failure_at, server.last_success_at)
  );
}

export function classifyPushHealth(input: PushHealthInput): PushHealth {
  if (!input.wanted) return "not-wanted";
  if (input.permission === "denied") return "permission-denied";
  if (!input.subscribed) return "revoked";
  if (input.keyMatches === false) return "key-mismatch";
  const server = input.server;
  if (server && lastSendFailed(server)) {
    return server.last_failure === "key-mismatch" ? "key-mismatch" : "delivery-failed";
  }
  if (server && (!server.registered || !server.owned)) return "server-forgot";
  return "healthy";
}

/** Health states that need the user to act. */
export function needsAttention(health: PushHealth): boolean {
  return (
    health === "revoked" ||
    health === "key-mismatch" ||
    health === "delivery-failed" ||
    health === "permission-denied" ||
    health === "server-forgot"
  );
}

/** Blocked-permission guidance; a page cannot re-prompt once permission is denied. */
export function deniedGuidance(): string {
  // The app also runs on a Mac.
  if (inPhoneApp()) return "Notifications are blocked. Allow them for aoe in your device's settings.";
  return isIOS()
    ? "Notifications are blocked. Turn them on in iOS Settings > Notifications > Agent of Empires."
    : "Notifications are blocked. Allow them in this site's browser settings.";
}

// Per device: the key is deliberately not in webUiSync's synced set.
const WANTED_KEY = "aoe.push.wanted";

/** `turning-off` lasts until the server has let this device go, also across a reload or a restart. */
export type PushIntent = "on" | "off" | "turning-off";

// One character each, so a full storage still takes a new intent over the old one.
const STORED: Record<PushIntent, string> = { on: "1", off: "0", "turning-off": "t" };

/** Null when this device was never asked, or asked before intent was recorded. */
export function readPushIntent(): PushIntent | null {
  const stored = safeGetItem(WANTED_KEY);
  return (Object.keys(STORED) as PushIntent[]).find((intent) => STORED[intent] === stored) ?? null;
}

/** False when storage refused it, so the intent before still counts. */
export function writePushIntent(intent: PushIntent): boolean {
  return safeSetItem(WANTED_KEY, STORED[intent]);
}
