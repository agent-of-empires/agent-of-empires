// Where this device's push subscription lives: in the browser, or in the phone app that shows the dashboard.

export interface DeviceSubscription {
  endpoint: string;
  /** What `/api/push/subscribe` stores. */
  body: { endpoint?: string; keys?: { p256dh?: string } };
  /** Whether it takes messages that show nothing; only the app says. */
  silent?: boolean;
  /** Whether it was made with this server key; null when the browser does not say. */
  keyMatches(publicKey: string): boolean | null;
  unsubscribe(): Promise<unknown>;
}

export interface PushDevice {
  /** Never prompts. */
  status(): Promise<{ permission: NotificationPermission; sub: DeviceSubscription | null }>;
  requestPermission(): Promise<NotificationPermission>;
  subscribe(publicKey: string): Promise<DeviceSubscription>;
}

/** What the phone app registers for the computer whose dashboard it shows. */
interface AppSubscription {
  endpoint: string;
  keys: { p256dh: string; auth: string };
  /** Whether this version of the app takes messages that show nothing. */
  silent: boolean;
}

/**
 * The phone app's side, put on the window before the page loads. The app sets it on the dashboard's
 * own page only, never in a frame, so a plugin page cannot ask for the phone's address
 * (`mobile/src/bridge.ts`).
 */
export interface AppPush {
  /** Never prompts. */
  status(): Promise<{ permission: NotificationPermission; subscription: AppSubscription | null }>;
  requestPermission(): Promise<NotificationPermission>;
  /** Makes new keys for this computer; the ones before are gone. */
  subscribe(): Promise<AppSubscription>;
  /** Forgets this computer's keys. */
  unsubscribe(): Promise<void>;
}

declare global {
  interface Window {
    aoeAppPush?: AppPush;
  }
}

export const inPhoneApp = (): boolean => typeof window !== "undefined" && !!window.aoeAppPush;

export class AppTooSlow extends Error {
  constructor() {
    super("The app did not answer.");
  }
}

/** Long enough for the app to ask Apple and Expo for its address. */
export const APP_ANSWER_MS = 20_000;

function answered<T>(call: Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new AppTooSlow()), APP_ANSWER_MS);
  });
  return Promise.race([call, late]).finally(() => clearTimeout(timer));
}

// What the app is still changing, also after the page gave up waiting. Until that has ended, nothing here knows which
// keys the app has.
const changes = new WeakMap<AppPush, Promise<unknown>>();

function appDevice(app: AppPush): PushDevice {
  const change = <T>(call: Promise<T>): Promise<T> => {
    changes.set(
      app,
      call.catch(() => {}),
    );
    return answered(call);
  };
  const wrap = (sub: AppSubscription): DeviceSubscription => ({
    endpoint: sub.endpoint,
    body: sub,
    silent: sub.silent,
    keyMatches: () => true, // the app's messages are not signed with the server key
    unsubscribe: () => change(app.unsubscribe()),
  });
  return {
    status: async () => {
      const { permission, subscription } = await answered(Promise.resolve(changes.get(app)).then(() => app.status()));
      return { permission, sub: subscription && wrap(subscription) };
    },
    requestPermission: () => app.requestPermission(), // no limit: it waits for the person
    subscribe: async () => wrap(await change(app.subscribe())),
  };
}

function wrapBrowser(sub: PushSubscription): DeviceSubscription {
  const json = sub.toJSON();
  return {
    endpoint: sub.endpoint,
    body: { endpoint: json.endpoint, keys: json.keys },
    keyMatches: (publicKey) => {
      const key = sub.options?.applicationServerKey;
      if (!key) return null;
      const have = new Uint8Array(key);
      const want = base64UrlToUint8Array(publicKey);
      return have.length === want.length && have.every((b, i) => b === want[i]);
    },
    unsubscribe: () => sub.unsubscribe(),
  };
}

const browserDevice: PushDevice = {
  status: async () => {
    const permission = Notification.permission;
    const reg = await navigator.serviceWorker.ready;
    const sub = await reg.pushManager.getSubscription();
    return { permission, sub: sub && wrapBrowser(sub) };
  },
  // WebKit resolves "denied" for a gestureless request even when already granted.
  requestPermission: async () => (Notification.permission === "granted" ? "granted" : Notification.requestPermission()),
  subscribe: async (publicKey) => {
    const reg = await navigator.serviceWorker.ready;
    return wrapBrowser(
      await reg.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: base64UrlToUint8Array(publicKey),
      }),
    );
  },
};

export const pushDevice = (): PushDevice => (window.aoeAppPush ? appDevice(window.aoeAppPush) : browserDevice);

function base64UrlToUint8Array(b64: string): Uint8Array<ArrayBuffer> {
  const padding = "=".repeat((4 - (b64.length % 4)) % 4);
  const raw = atob((b64 + padding).replace(/-/g, "+").replace(/_/g, "/"));
  const buffer = new ArrayBuffer(raw.length);
  const out = new Uint8Array(buffer);
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return out;
}
