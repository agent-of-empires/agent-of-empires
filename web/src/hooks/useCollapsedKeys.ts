import { useCallback, useEffect, useState } from "react";
import { safeGetItem, safeKeys, safeRemoveItem, safeSetItem } from "../lib/safeStorage";

export interface CollapsedKeys {
  isCollapsed: (key: string) => boolean;
  toggle: (key: string) => void;
  /** Moves each flag whose key `rename` maps to another, dropping the old key. */
  moveKeys: (rename: (key: string) => string | null) => void;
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

  const moveKeys = useCallback(
    (rename: (key: string) => string | null) =>
      setMap((prev) => {
        const next = { ...prev };
        const stale = safeKeys(prefix).map((k) => k.slice(prefix.length));
        for (const key of new Set([...Object.keys(prev), ...stale])) {
          const to = rename(key);
          if (to === null || to === key) continue;
          if (prev[key] ?? stored(key)) next[to] = true;
          next[key] = false;
        }
        return next;
      }),
    [prefix, stored],
  );

  useEffect(() => {
    for (const [key, collapsed] of Object.entries(map)) {
      if (collapsed) safeSetItem(`${prefix}${key}`, "1");
      else safeRemoveItem(`${prefix}${key}`);
    }
  }, [map, prefix]);

  return { isCollapsed, toggle, moveKeys };
}
