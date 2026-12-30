import { useEffect, useState } from "react";

/**
 * Ids to keep mounted: the active session first, then the most recently
 * active ones, never more than `limit`. Without `persistent`, only the active one.
 * A null active id retains the existing listed views during a create handoff.
 */
export function usePersistentSessionIds(
  activeId: string | null,
  available: { has(id: string): boolean },
  persistent: boolean,
  limit: number,
): string[] {
  const [recentIds, setRecentIds] = useState<string[]>([]);

  useEffect(() => {
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled) return;
      if (!persistent) {
        setRecentIds([]);
        return;
      }
      setRecentIds((ids) => {
        const inactive = ids
          .filter((id) => id !== activeId)
          .filter((id) => available.has(id))
          .slice(0, Math.max(0, limit - (activeId === null ? 0 : 1)));
        const next = activeId === null ? inactive : [activeId, ...inactive];
        return next.join("\0") === ids.join("\0") ? ids : next;
      });
    });
    return () => {
      cancelled = true;
    };
  }, [activeId, available, limit, persistent]);

  // Sliced here so a stale list never mounts one view over the limit before the effect runs.
  const active = activeId === null ? [] : [activeId];
  return persistent ? [...active, ...recentIds.filter((id) => id !== activeId)].slice(0, limit) : active;
}
