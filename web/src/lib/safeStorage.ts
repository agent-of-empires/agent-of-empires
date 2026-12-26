// Centralised localStorage helpers that swallow QuotaExceededError, private-mode
// SecurityError, and other storage-disabled throws. Use these for any non-critical
// write where best-effort persistence is acceptable. Modules that need to know
// whether the write succeeded (e.g. structured view state cache for eviction-on-quota)
// can branch on safeSetItem's boolean return. Modules that must hard-fail on
// quota (token.ts auth secret, deviceBinding.ts) continue to call
// `window.localStorage.setItem` directly with an `eslint-disable-next-line` and
// keep their own rethrow contracts.

function getStorage(): Storage | null {
  try {
    return (globalThis as { localStorage?: Storage }).localStorage ?? null;
  } catch {
    return null;
  }
}

// Optional sync chokepoint registered by webUiSync.ts; removals report `value === null`.
let syncMatcher: ((key: string) => boolean) | null = null;
let syncHandler: ((key: string, value: string | null) => void) | null = null;

export function configureStorageSync(
  matcher: (key: string) => boolean,
  handler: (key: string, value: string | null) => void,
): void {
  syncMatcher = matcher;
  syncHandler = handler;
}

function notifySync(key: string, value: string | null): void {
  // A sync failure must not change the result of the local write.
  try {
    if (syncMatcher?.(key)) syncHandler?.(key, value);
  } catch {
    // sync is best-effort
  }
}

export function safeSetItem(key: string, value: string): boolean {
  const storage = getStorage();
  if (!storage) return false;
  try {
    storage.setItem(key, value);
    notifySync(key, value);
    return true;
  } catch {
    return false;
  }
}

/** Whether the key is gone: true without storage, false when storage refuses the removal. */
export function safeRemoveItem(key: string): boolean {
  const storage = getStorage();
  if (!storage) return true;
  try {
    storage.removeItem(key);
    notifySync(key, null);
    return true;
  } catch {
    return false;
  }
}

export function safeGetItem(key: string): string | null {
  const storage = getStorage();
  if (!storage) return null;
  try {
    return storage.getItem(key);
  } catch {
    return null;
  }
}

/** The stored keys that start with `prefix`; none without storage. */
export function safeKeys(prefix: string): string[] {
  const storage = getStorage();
  if (!storage) return [];
  try {
    return Array.from({ length: storage.length }, (_, i) => storage.key(i) ?? "").filter((k) => k.startsWith(prefix));
  } catch {
    return [];
  }
}

export function isQuotaExceededError(err: unknown): boolean {
  if (!(err instanceof DOMException)) return false;
  return (
    err.name === "QuotaExceededError" ||
    err.name === "NS_ERROR_DOM_QUOTA_REACHED" ||
    err.code === 22 ||
    err.code === 1014
  );
}
