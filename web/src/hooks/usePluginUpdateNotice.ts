import { useCallback, useEffect, useState } from "react";

import { dismissPluginUpdateNotice, fetchCachedPluginUpdates, type PluginUpdateNotice } from "../lib/api";

/** Fired when the dashboard changes what there is to announce. */
export const PLUGIN_UPDATES_CHANGED = "aoe-plugin-updates-changed";

const POLL_MINUTES = 60;

/** The plugin updates the Daemon says to announce, or `null` when nothing should show. */
export function usePluginUpdateNotice(): { updates: PluginUpdateNotice[]; dismiss: () => void } | null {
  const [updates, setUpdates] = useState<PluginUpdateNotice[]>([]);

  useEffect(() => {
    let cancelled = false;
    let latest = 0;
    const read = async () => {
      const seq = ++latest;
      const res = await fetchCachedPluginUpdates();
      if (!cancelled && seq === latest && res) setUpdates(res.pending);
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") void read();
    };
    const initial = setTimeout(() => void read(), 0);
    const timer = setInterval(() => void read(), POLL_MINUTES * 60_000);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener(PLUGIN_UPDATES_CHANGED, read);
    return () => {
      cancelled = true;
      clearTimeout(initial);
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener(PLUGIN_UPDATES_CHANGED, read);
    };
  }, []);

  const dismiss = useCallback(() => {
    void dismissPluginUpdateNotice(updates);
    setUpdates([]);
  }, [updates]);

  return updates.length > 0 ? { updates, dismiss } : null;
}
