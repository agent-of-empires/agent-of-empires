import { useCallback, useEffect, useRef, useState } from "react";
import { safeGetItem, safeKeys, safeRemoveItem, safeSetItem } from "../lib/safeStorage";
import { flushWebUiSync } from "../lib/webUiSync";

/** Whether `moveKeys` leaves the old keys, and which keys it clears first. */
interface MoveOptions {
  keepOld?: boolean;
  stale?: (key: string) => boolean;
}

export interface CollapsedKeys {
  isCollapsed: (key: string) => boolean;
  toggle: (key: string) => void;
  /** Copies each flag whose key `rename` maps to another. */
  moveKeys: (rename: (key: string) => string | null, opts?: MoveOptions) => void;
}

/** Collapsed flags for one sidebar level, remembered under `prefix` in local storage. */
export function useCollapsedKeys(prefix: string): CollapsedKeys {
  const [map, setMap] = useState<Record<string, boolean>>({});
  const stored = useCallback((key: string) => safeGetItem(`${prefix}${key}`) === "1", [prefix]);
  const isCollapsed = useCallback((key: string) => map[key] ?? stored(key), [map, stored]);
  // Keep the updater pure: StrictMode double-invokes it, so persist in an effect.
  const toggle = useCallback(
    (key: string) => setMap((prev) => ({ ...prev, [key]: !(prev[key] ?? stored(key)) })),
    [stored],
  );

  // A move follows a rename the Daemon already has, so it syncs at once rather than after the debounce.
  const syncNow = useRef(false);
  const moveKeys = useCallback(
    (rename: (key: string) => string | null, { keepOld = false, stale }: MoveOptions = {}) => {
      syncNow.current = true;
      setMap((prev) => {
        const next = { ...prev };
        const keys = new Set([...Object.keys(prev), ...safeKeys(prefix).map((k) => k.slice(prefix.length))]);
        for (const key of keys) if (stale?.(key)) next[key] = false;
        for (const key of keys) {
          const to = rename(key);
          if (to === null || to === key) continue;
          if (prev[key] ?? stored(key)) next[to] = true;
          if (!keepOld) next[key] = false;
        }
        return next;
      });
    },
    [prefix, stored],
  );

  useEffect(() => {
    for (const [key, collapsed] of Object.entries(map)) {
      if (collapsed) safeSetItem(`${prefix}${key}`, "1");
      else safeRemoveItem(`${prefix}${key}`);
    }
    if (syncNow.current) {
      syncNow.current = false;
      flushWebUiSync();
    }
  }, [map, prefix]);

  return { isCollapsed, toggle, moveKeys };
}
