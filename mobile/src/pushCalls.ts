import type { Server } from "./servers.ts";

/** What the dashboard asks through `window.aoeAppPush` (web/src/lib/pushDevice.ts). */
export const PUSH_CALLS = ["status", "requestPermission", "subscribe", "unsubscribe"] as const;
export type PushCall = (typeof PUSH_CALLS)[number];

export interface StoredSubscription {
  endpoint: string;
  p256dh: string;
  auth: string;
}

/** The phone's own side: iOS, Expo, and the keys in modules/aoe-push. */
export interface PushPhone {
  permission(ask: boolean): Promise<NotificationPermission>;
  /** The phone's address with Expo. Needs the network. */
  token(): Promise<string>;
  load(origin: string): Promise<StoredSubscription | null>;
  /** Makes new keys for this server. Its name stands in its notifications. */
  create(origin: string, endpoint: string, name: string): Promise<StoredSubscription>;
  rename(origin: string, name: string): Promise<void>;
  /** Its number on the app's icon goes too. */
  forget(origin: string): Promise<void>;
  /** Only that number. */
  clearCount(origin: string): Promise<void>;
  /** Puts a server's number on the icon. An older one than the stored one changes nothing. */
  setCount(origin: string, badge: number, badgeAt: number): Promise<void>;
}

/** `silent`: the app takes a message that only brings a number for the icon. */
const forDashboard = ({ endpoint, p256dh, auth }: StoredSubscription) => ({
  endpoint,
  keys: { p256dh, auth },
  silent: true,
});

/** What a page says about its own server. Only with notifications on: else no message would ever correct it. */
export async function pageCount(phone: PushPhone, origin: string, badge: number, badgeAt: number): Promise<void> {
  if (!(await phone.load(origin))) return;
  await phone.setCount(origin, badge, badgeAt);
  // Turned off meanwhile.
  if (!(await phone.load(origin))) await phone.clearCount(origin);
}

/** Shorter than the dashboard's own limit, so no keys are made after it has given up. */
const TOKEN_LIMIT_MS = 15_000;

function inTime<T>(work: Promise<T>, limit: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error("Apple or Expo did not answer. Check your connection and try again.")),
      limit,
    );
  });
  return Promise.race([work, late]).finally(() => clearTimeout(timer));
}

/** The last "turn on" of each computer that still waits for Expo. */
const turningOn = new Map<string, symbol>();

/** Turns a computer's notifications off, also when "turn on" still waits. */
export function forgetPush(phone: PushPhone, origin: string): Promise<void> {
  turningOn.delete(origin);
  return phone.forget(origin);
}

async function subscribe(phone: PushPhone, { origin, name }: Server, limit: number): Promise<StoredSubscription> {
  const turn = Symbol();
  turningOn.set(origin, turn);
  try {
    const token = await inTime(phone.token(), limit);
    if (turningOn.get(origin) !== turn) throw new Error("Notifications were turned off in the meantime.");
    return await phone.create(origin, `expo:${token}`, name);
  } finally {
    if (turningOn.get(origin) === turn) turningOn.delete(origin);
  }
}

/** Answers one call for the page of `server`. */
export async function answerPush(
  phone: PushPhone,
  server: Server,
  call: PushCall,
  limit = TOKEN_LIMIT_MS,
): Promise<unknown> {
  switch (call) {
    case "status": {
      const [permission, stored] = await Promise.all([phone.permission(false), phone.load(server.origin)]);
      return { permission, subscription: stored && forDashboard(stored) };
    }
    case "requestPermission":
      return phone.permission(true);
    case "subscribe":
      return forDashboard(await subscribe(phone, server, limit));
    case "unsubscribe":
      return forgetPush(phone, server.origin);
  }
}

/** What a notification says once it was opened: the computer whose keys opened it, and the address inside. */
export interface Tapped {
  origin: string;
  url?: string;
}

/** A choice or typed reply on a notification, with the signed capability for the server. */
export interface ActionTapped extends Tapped {
  token: string;
}

type Ask = (
  url: string,
  init: { method: "POST"; headers: { "Content-Type": string }; body: string },
) => Promise<{ ok: boolean; status: number }>;

/** Answers on the server without opening the app. False when refused, so the caller opens the page. */
export async function resolveAction(
  action: ActionTapped,
  text: string | undefined,
  ask: Ask = (url, init) => fetch(url, init),
): Promise<boolean> {
  const body = text === undefined ? { token: action.token } : { token: action.token, text };
  try {
    const response = await ask(`${action.origin}/api/push/action`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    // Only the daemon's 204 means the worker took the answer. A 200 may be a sign-in page.
    return response.status === 204;
  } catch {
    return false;
  }
}

/** Tells a new tap from one already seen: the tap that started the app can also reach the listener. The identifier
 *  alone is not enough, as every message of a session has the same one. */
export function onlyNewTaps() {
  let last = "";
  return ({ date, request }: { date: number; request: { identifier: string } }): boolean => {
    const tap = `${date} ${request.identifier}`;
    if (tap === last) return false;
    last = tap;
    return true;
  };
}

/** Where it leads: always to that computer, whatever the address says. */
export function tapTarget(tapped: Tapped, servers: readonly Server[]): { origin: string; link?: string } | null {
  if (!servers.some((s) => s.origin === tapped.origin)) return null;
  try {
    const { pathname, search, hash } = new URL(tapped.url ?? "");
    const link = tapped.origin + pathname + search + hash;
    // A path without a slash at its start would change the host.
    if (new URL(link).origin === tapped.origin) return { origin: tapped.origin, link };
  } catch {
    // No address, or a broken one: the computer alone.
  }
  return { origin: tapped.origin };
}
