import { useMemo } from "react";
import type { SessionResponse } from "../lib/types";
import { usePluginAttention } from "../lib/pluginUiContext";
import { sessionNeedsAttention, sessionNeedsYou } from "../lib/sidebarSort";
import { useUnreadIndicatorEnabled } from "../lib/unreadIndicator";

/** The Sessions needing you, for the sidebar toggle's badge. Hidden ones count only with `countHidden`, which a
 *  focus-mode window sets for its own session. */
export function useNeedsYouCount(sessions: readonly SessionResponse[], countHidden = false): number {
  const pluginAttention = usePluginAttention();
  const unreadCounts = useUnreadIndicatorEnabled();
  return useMemo(() => {
    const needs = countHidden ? sessionNeedsAttention : sessionNeedsYou;
    return sessions.filter((s) => needs(s, pluginAttention, unreadCounts)).length;
  }, [sessions, countHidden, pluginAttention, unreadCounts]);
}
