// Holds the screen on for dictation and a plugin page's voice panel (through the
// dashboard's speech bridge). The platform drops a wake lock whenever the page
// hides, so it is taken again on the way back. A browser without the API, or one
// that refuses the request, is not an error: the loop works, the screen just
// sleeps on its own timeout.

interface WakeLockSentinelLike {
  readonly released: boolean;
  release(): Promise<void>;
  addEventListener(type: "release", listener: () => void): void;
}

export interface WakeLockNavigatorLike {
  wakeLock?: { request(type: "screen"): Promise<WakeLockSentinelLike> };
}

function navigatorWakeLock(): WakeLockNavigatorLike {
  return navigator as unknown as WakeLockNavigatorLike;
}

/** Whether this browser can keep the screen on, so callers can say so up front. */
export function wakeLockSupported(nav: WakeLockNavigatorLike = navigatorWakeLock()): boolean {
  return typeof nav.wakeLock?.request === "function";
}

/**
 * Requests a screen wake lock and keeps re-acquiring it after the page hides
 * and returns. Returns the release function; calling it twice is harmless.
 */
export function holdScreenWakeLock(
  nav: WakeLockNavigatorLike = navigatorWakeLock(),
  doc: Document = document,
): () => void {
  const api = nav.wakeLock;
  if (!api) return () => {};

  let held = true;
  let requesting = false;
  let sentinel: WakeLockSentinelLike | null = null;

  const acquire = () => {
    if (!held || requesting) return;
    if (sentinel?.released) sentinel = null;
    if (sentinel) return;
    requesting = true;
    void api.request("screen").then(
      (next) => {
        requesting = false;
        if (!held) {
          void next.release().catch(() => {});
          return;
        }
        sentinel = next;
        next.addEventListener("release", () => {
          if (sentinel === next) sentinel = null;
        });
      },
      () => {
        requesting = false;
      },
    );
  };

  const onVisibility = () => {
    if (doc.visibilityState === "visible") acquire();
  };

  doc.addEventListener("visibilitychange", onVisibility);
  acquire();

  return () => {
    held = false;
    doc.removeEventListener("visibilitychange", onVisibility);
    const current = sentinel;
    sentinel = null;
    // Release rejects if the platform already took the lock away.
    if (current && !current.released) void current.release().catch(() => {});
  };
}
