import { useCallback, useEffect, useRef, useState } from "react";

import { dismissPluginUpdateNotice, fetchCachedPluginUpdates, type PluginUpdateNotice } from "../lib/api";
import { onDaemonChanged, onServerDownChange } from "../lib/connectionState";

/** Fired when the dashboard changes what there is to announce. */
export const PLUGIN_UPDATES_CHANGED = "aoe-plugin-updates-changed";

export const PLUGIN_UPDATES_POLL_MS = 60 * 60_000;

const dismissalKey = (u: PluginUpdateNotice) => `${u.source} ${u.id}@${u.version}`;

/** The plugin updates the Daemon says to announce, or `null` when nothing should show. */
export function usePluginUpdateNotice(): { updates: PluginUpdateNotice[]; dismiss: () => void } | null {
  const [updates, setUpdates] = useState<PluginUpdateNotice[]>([]);

  // Moved on by each read, a dismissal and a lost Daemon, so an older answer is dropped.
  const latest = useRef(0);
  // Hidden for this Daemon epoch even when the Daemon refuses to save the dismissal.
  const dismissed = useRef(new Set<string>());

  useEffect(() => {
    let cancelled = false;
    const read = async () => {
      const seq = ++latest.current;
      const res = await fetchCachedPluginUpdates();
      if (cancelled || seq !== latest.current) return;
      setUpdates(res ? res.pending.filter((u) => !dismissed.current.has(dismissalKey(u))) : []);
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") void read();
    };
    const forget = () => {
      latest.current += 1;
      setUpdates([]);
    };
    const offDown = onServerDownChange((down) => {
      if (down) forget();
    });
    const offChanged = onDaemonChanged((restarted) => {
      if (restarted) dismissed.current.clear();
      forget();
      void read();
    });
    const initial = setTimeout(() => void read(), 0);
    const timer = setInterval(() => void read(), PLUGIN_UPDATES_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener(PLUGIN_UPDATES_CHANGED, read);
    return () => {
      cancelled = true;
      offDown();
      offChanged();
      clearTimeout(initial);
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener(PLUGIN_UPDATES_CHANGED, read);
    };
  }, []);

  const dismiss = useCallback(() => {
    latest.current += 1;
    for (const u of updates) dismissed.current.add(dismissalKey(u));
    void dismissPluginUpdateNotice(updates);
    setUpdates([]);
  }, [updates]);

  return updates.length > 0 ? { updates, dismiss } : null;
}
