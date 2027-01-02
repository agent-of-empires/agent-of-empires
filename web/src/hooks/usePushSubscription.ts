import { useEffect, useSyncExternalStore } from "react";
import { onDaemonChanged } from "../lib/connectionState";
import { isIOS, isNativeApp, isSecureOrigin, isStandalone, supportsPush } from "../lib/platform";
import { tellAppCountAgain } from "../lib/phoneApp";
import { AppTooSlow, inPhoneApp, pushDevice, type DeviceSubscription } from "../lib/pushDevice";
import {
  classifyPushHealth,
  isRetired,
  readPushIntent,
  writePushIntent,
  type PushHealth,
  type ServerSubscriptionStatus,
} from "../lib/pushHealth";

export type PushState =
  | { kind: "loading" }
  | { kind: "off" }
  | { kind: "asking" }
  | { kind: "subscribing" }
  /** `problem`: why turning off failed, empty when there is nothing to add. */
  | { kind: "enabled"; problem?: string }
  | { kind: "sending-test" }
  | { kind: "disabling" }
  | { kind: "denied" }
  | {
      kind: "unsupported";
      reason: "native-app" | "no-api" | "ios-not-standalone" | "insecure-origin";
    }
  | { kind: "disabled-by-server" }
  | { kind: "error"; message: string };

const iosTab = () => isIOS() && !isStandalone() && !inPhoneApp();

/** Null when push can be used; otherwise the reason it can't. */
function unsupportedState(): PushState | null {
  if (inPhoneApp()) return null;
  if (isNativeApp()) return { kind: "unsupported", reason: "native-app" };
  if (!isSecureOrigin()) return { kind: "unsupported", reason: "insecure-origin" };
  if (supportsPush()) return null;
  return { kind: "unsupported", reason: iosTab() ? "ios-not-standalone" : "no-api" };
}

const messageOf = (e: unknown) => (e instanceof Error ? e.message : String(e));
const errorState = (e: unknown): PushState => ({
  kind: "error",
  message:
    e instanceof AppTooSlow
      ? "The aoe app took too long to respond, so notifications may not be on. Press Enable notifications to try again."
      : messageOf(e),
});

function postPush(path: string, body: unknown): Promise<Response> {
  return fetch(`/api/push/${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
}

interface PushStatus {
  enabled: boolean;
  public_key?: string;
  /** Whether the daemon has a passphrase login, and so needs each row bound to one. */
  login_required?: boolean;
  subscription?: ServerSubscriptionStatus;
}

async function fetchStatus(endpoint: string | undefined): Promise<PushStatus> {
  const headers = endpoint ? { "X-Aoe-Push-Endpoint": endpoint } : undefined;
  const resp = await fetch("/api/push/status", { headers });
  if (!resp.ok) throw new Error(`Could not fetch push status (${resp.status})`);
  return (await resp.json()) as PushStatus;
}

/** Throws unless the server has let this device go. A refusal or a lost answer does not say, so the status decides. */
async function removeFromServer({ endpoint, body }: DeviceSubscription): Promise<void> {
  let failure: unknown;
  try {
    const resp = await postPush("unsubscribe", body);
    if (resp.ok) return;
    failure = new Error(`Server returned ${resp.status}`);
  } catch (e) {
    failure = e;
  }
  const status = await fetchStatus(endpoint).catch(() => null);
  if (status?.subscription?.registered !== false) throw failure;
}

/**
 * A browser's address dies with its subscription. The app's address stays alive, so its keys go
 * only after the server has let go; until then they are needed to read what still arrives. Keys
 * left behind after that do no harm: nothing is sent to them.
 */
async function removeAppDevice(sub: DeviceSubscription): Promise<void> {
  await removeFromServer(sub);
  await sub.unsubscribe().catch(() => {});
}

/** Carries out the intent `turning-off`, which stays when this throws. */
async function turnOff(sub: DeviceSubscription | null): Promise<void> {
  if (sub && inPhoneApp()) {
    await removeAppDevice(sub);
  } else if (sub && (await sub.unsubscribe().catch(() => false))) {
    await postPush("unsubscribe", sub.body).catch(() => {});
  } else if (sub) {
    // The browser kept it, so only the server can end the messages.
    await removeFromServer(sub);
  }
  if (readPushIntent() === "turning-off") writePushIntent("off");
}

async function testFailureMessage(resp: Response): Promise<string | null> {
  const result = (await resp.json().catch(() => ({}))) as { reason?: string | null };
  switch (result.reason) {
    case null:
    case undefined:
      return null;
    case "key-mismatch":
      return "The push service rejected this device's key. Enable notifications again.";
    case "gone":
      return "This device's subscription has expired. Enable notifications again.";
    case "ineligible":
      return "This device is not registered for notifications with your current login. Enable notifications again.";
    default:
      return `The push service did not deliver the test (${result.reason}).`;
  }
}

interface Snapshot {
  state: PushState;
  health: PushHealth;
}

const INITIAL: Snapshot = { state: { kind: "loading" }, health: "unknown" };

// One store shared by every mounted consumer, so the banner and the settings
// panel converge without a remount. It resets when the last consumer unmounts,
// or when the action running at that moment settles.
let snapshot = INITIAL;
const listeners = new Set<() => void>();
// A refresh must not run over an action in flight, and actions do not overlap.
let busy = false;
// A refresh asked for during an action, such as a reconnect while permission is pending, runs once it settles.
let refreshQueued = false;
// Bumped by every refresh and action; writes from an older generation are dropped.
let generation = 0;
// What refreshes still change on the server; actions wait for all of it so none lands after them.
let registration: Promise<unknown> = Promise.resolve();

function reset() {
  generation++;
  busy = false;
  refreshQueued = false;
  snapshot = INITIAL;
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0 && !busy) reset();
  };
}

function publish(gen: number, next: Partial<Snapshot>) {
  if (gen !== generation) return;
  snapshot = { ...snapshot, ...next };
  listeners.forEach((l) => l());
}

async function refresh() {
  if (busy) {
    refreshQueued = true;
    return;
  }
  const gen = ++generation;
  const live = () => gen === generation;
  const unsupported = unsupportedState();
  if (unsupported) return publish(gen, { state: unsupported, health: "unknown" });
  try {
    const { permission: perm, sub } = await pushDevice().status();
    if (!live()) return;
    let status: PushStatus;
    try {
      status = await fetchStatus(sub?.endpoint);
    } catch (e) {
      if (!live()) return;
      const intent = readPushIntent();
      const on = perm === "granted" && !!sub && (intent ? intent !== "off" : !inPhoneApp());
      if (on && !intent) writePushIntent("on");
      if (perm === "denied") publish(gen, { state: { kind: "denied" } });
      else if (on && intent === "turning-off") throw e;
      else publish(gen, { state: { kind: on ? "enabled" : "off" } });
      return;
    }
    if (!live()) return;
    if (!status.enabled) return publish(gen, { state: { kind: "disabled-by-server" }, health: "unknown" });
    const intent = readPushIntent();
    const registered = status.subscription?.registered === true;
    // A row under a stored Off is one to remove, never a reason to turn on again.
    if (intent === "off" && registered) writePushIntent("turning-off");
    if (intent === "turning-off" || (intent === "off" && registered)) {
      const removal = turnOff(sub);
      registration = Promise.all([registration, removal.catch(() => {})]);
      const problem = await removal.then(() => null, messageOf);
      const state: PushState = problem === null ? { kind: "off" } : { kind: "enabled", problem };
      return publish(gen, { health: "not-wanted", state: perm === "denied" ? { kind: "denied" } : state });
    }
    // Subscriptions made before intent was recorded count as wanted. The app's keys alone do not.
    const known = registered || !inPhoneApp();
    const wanted = intent === "on" || (intent === null && perm === "granted" && !!sub && known);
    if (wanted) writePushIntent("on");
    let next = classifyPushHealth({
      wanted,
      permission: perm,
      subscribed: !!sub,
      keyMatches: sub && status.public_key ? sub.keyMatches(status.public_key) : null,
      server: status.subscription ?? null,
    });
    // Re-binds the sub to the current token (#3386), restores one the server dropped, or
    // saves a row the server has not persisted (session_bound false), including a legacy row
    // a passphrase daemon cannot give notification buttons until it re-registers.
    const unbound = status.subscription?.session_bound === false;
    // The server would encrypt with keys this device no longer has.
    const serverKey = status.subscription?.p256dh;
    const otherKeys = !!serverKey && serverKey !== sub?.body.keys?.p256dh;
    // An update of the app can change what it takes.
    const stored = status.subscription?.silent;
    const outdated = sub?.silent !== undefined && stored !== undefined && stored !== sub.silent;
    if (
      sub &&
      wanted &&
      perm === "granted" &&
      !isRetired(status.subscription ?? null) && // only Enable makes new keys
      (next === "server-forgot" || (next === "healthy" && !status.subscription) || unbound || otherKeys || outdated)
    ) {
      const post = postPush("subscribe", sub.body).catch(() => null);
      registration = Promise.all([registration, post]);
      // Re-posting only restores the server binding; it does not fix a browser key mismatch
      // or a permanent delivery failure, so those health states must survive a successful POST.
      // A failed POST must not leave a row looking healthy that is missing, unbound or for other keys.
      const ok = (await post)?.ok === true;
      if (ok && (next === "server-forgot" || next === "healthy")) next = "healthy";
      else if (!ok && next === "healthy" && (!status.subscription || unbound || otherKeys)) next = "server-forgot";
    }
    if (perm === "denied") publish(gen, { health: next, state: { kind: "denied" } });
    else publish(gen, { health: next, state: { kind: perm === "granted" && sub && wanted ? "enabled" : "off" } });
  } catch (e) {
    // Not Off while the server may still send, and Turn off stays there to press.
    if (readPushIntent() === "turning-off")
      publish(gen, { health: "not-wanted", state: { kind: "enabled", problem: messageOf(e) } });
    else publish(gen, { state: errorState(e) });
  }
}

/** Starts an exclusive action; null when another one is already running. */
function beginAction(): number | null {
  if (busy) return null;
  busy = true;
  return ++generation;
}

function endAction(gen: number) {
  if (gen !== generation) return;
  busy = false;
  if (listeners.size === 0) return reset();
  if (refreshQueued) {
    refreshQueued = false;
    void refresh();
  }
}

// Also the repair path: iOS only allows requestPermission and a first subscribe inside a
// user gesture, so the permission request stays the first await of a click handler.
async function enable() {
  const unsupported = unsupportedState();
  if (unsupported) return publish(generation, { state: unsupported });
  const gen = beginAction();
  if (gen === null) return;
  publish(gen, { state: { kind: "asking" } });
  const device = pushDevice();
  try {
    if ((await device.requestPermission()) !== "granted") {
      return publish(gen, {
        state: iosTab() ? { kind: "unsupported", reason: "ios-not-standalone" } : { kind: "denied" },
      });
    }
    await registration;
    if (readPushIntent() === "turning-off") writePushIntent("on");
    publish(gen, { state: { kind: "subscribing" } });
    const vapidResp = await fetch("/api/push/vapid-public-key");
    if (!vapidResp.ok) {
      return publish(gen, { state: { kind: "error", message: `Server returned ${vapidResp.status} for VAPID key` } });
    }
    const { public_key } = (await vapidResp.json()) as { public_key: string };
    let { sub } = await device.status();
    // A 404/410 permanently retires a browser endpoint. Re-subscribing the same
    // endpoint only stores a dead subscription again, so renew it before posting.
    const status = sub ? await fetchStatus(sub.endpoint) : null;
    const keyMismatch = sub && sub.keyMatches(public_key) !== true;
    let registered = status?.subscription?.registered === true;
    if (sub && (keyMismatch || isRetired(status?.subscription ?? null))) {
      const stale = sub.endpoint;
      const unsubscribed = await sub.unsubscribe().catch(() => false);
      if (!unsubscribed && (await device.status()).sub?.endpoint === stale) {
        throw new Error("Could not unsubscribe the expired notification subscription");
      }
      // Browser ownership is already retired; a failed server cleanup must
      // not block registering the replacement endpoint.
      await postPush("unsubscribe", sub.body).catch(() => {});
      sub = null;
      registered = false;
    }
    sub ??= await device.subscribe(public_key);
    // Before the server can know the device: its answer can get lost, or come after an Off from another tab.
    const wasOn = readPushIntent() === "on";
    writePushIntent("on");
    // Also refreshes the server-side origin after the dashboard moved (#1188).
    const subscribeResp = await postPush("subscribe", sub.body);
    if (!subscribeResp.ok) {
      // Don't keep a subscription the server has no record of, nor drop one that still works.
      if (!registered) {
        const dropped = inPhoneApp() ? removeAppDevice(sub).then(() => true) : sub.unsubscribe();
        if ((await dropped.catch(() => false)) && !wasOn) writePushIntent("off");
      }
      return publish(gen, {
        state: { kind: "error", message: `Server returned ${subscribeResp.status} on subscribe` },
      });
    }
    tellAppCountAgain();
    publish(gen, { health: "healthy", state: { kind: "enabled" } });
  } catch (e) {
    publish(gen, { state: errorState(e) });
  } finally {
    endAction(gen);
  }
}

async function disable() {
  const gen = beginAction();
  if (gen === null) return;
  // An Off that can't be kept would be undone by the next refresh.
  if (!writePushIntent("turning-off")) {
    publish(gen, { state: { kind: "enabled", problem: "" } });
    return endAction(gen);
  }
  publish(gen, { health: "not-wanted", state: { kind: "disabling" } });
  try {
    await registration;
    const { sub } = await pushDevice().status();
    await turnOff(sub);
    publish(gen, { state: { kind: "off" } });
  } catch (e) {
    publish(gen, { state: { kind: "enabled", problem: messageOf(e) } });
  } finally {
    endAction(gen);
  }
}

async function sendTest() {
  const gen = beginAction();
  if (gen === null) return;
  const before = snapshot.state;
  publish(gen, { state: { kind: "sending-test" } });
  try {
    await registration;
    const { sub } = await pushDevice().status();
    if (!sub) return publish(gen, { state: { kind: "error", message: "No active subscription" } });
    const resp = await postPush("test", { endpoint: sub.endpoint });
    if (!resp.ok)
      return publish(gen, { state: { kind: "error", message: `Test failed: server returned ${resp.status}` } });
    const failure = await testFailureMessage(resp);
    if (failure) return publish(gen, { health: "delivery-failed", state: { kind: "error", message: failure } });
    publish(gen, { state: before.kind === "enabled" ? before : { kind: "enabled" } });
  } catch (e) {
    publish(gen, { state: errorState(e) });
  } finally {
    endAction(gen);
  }
}

export function usePushSubscription() {
  const { state, health } = useSyncExternalStore(subscribe, () => snapshot);

  useEffect(() => {
    const timer = setTimeout(() => {
      void refresh();
    }, 0);
    const onVisibility = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onVisibility);
    // A restarted Daemon may have turned push on or off.
    const offDaemonChanged = onDaemonChanged(() => void refresh());
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
      offDaemonChanged();
    };
  }, []);

  return { state, health, enable, disable, sendTest, refresh };
}
