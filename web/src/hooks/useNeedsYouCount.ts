import { useMemo } from "react";
import type { SessionResponse } from "../lib/types";
import { listedPluginPages, pageCount, pageCountedSessions, pageName } from "../lib/pluginPages";
import { usePluginAttention, usePluginPages, usePluginUiEntries } from "../lib/pluginUiContext";
import { sessionNeedsAttention, sessionNeedsYou } from "../lib/sidebarSort";
import { useUnreadIndicatorEnabled } from "../lib/unreadIndicator";

export const needsYouText = (count: number) => `${count} need${count === 1 ? "s" : ""} you`;

function useNeedsYouSessions(sessions: readonly SessionResponse[], countHidden = false): SessionResponse[] {
  const pluginAttention = usePluginAttention();
  const unreadCounts = useUnreadIndicatorEnabled();
  return useMemo(() => {
    const needs = countHidden ? sessionNeedsAttention : sessionNeedsYou;
    return sessions.filter((s) => needs(s, pluginAttention, unreadCounts));
  }, [sessions, countHidden, pluginAttention, unreadCounts]);
}

/** The Sessions needing you, for the sidebar toggle's badge. Hidden ones count only with `countHidden`, which a
 *  focus-mode window sets for its own session. */
export function useNeedsYouCount(sessions: readonly SessionResponse[], countHidden = false): number {
  return useNeedsYouSessions(sessions, countHidden).length;
}

export interface PhoneNeedsYou {
  count: number;
  text: string;
  /** A plugin page is among what is counted. */
  pageWaits: boolean;
}

/** What a phone's ☰ counts, as its drawer lists the plugin pages too: the Sessions needing you and the pages' own
 *  counts. A Session that a page counts is left to the first such page, so nothing counts twice. */
export function usePhoneNeedsYou(sessions: readonly SessionResponse[]): PhoneNeedsYou {
  const needing = useNeedsYouSessions(sessions);
  const pages = usePluginPages();
  const entries = usePluginUiEntries();
  return useMemo(() => {
    const waiting = listedPluginPages(pages).filter((page) => pageCount(entries, page));
    const covered = new Set<unknown>();
    let paged = 0;
    for (const page of waiting) {
      const named = new Set(pageCountedSessions(entries, page));
      const again = [...named].filter((id) => covered.has(id)).length;
      paged += Math.max(0, (pageCount(entries, page)?.count ?? 0) - again);
      named.forEach((id) => covered.add(id));
    }
    const own = needing.filter((s) => !covered.has(s.id)).length;
    const names = waiting.map((page) => pageName(entries, page));
    return {
      count: own + paged,
      text: (own > 0 || !names.length ? [needsYouText(own), ...names] : names).join("; "),
      pageWaits: waiting.length > 0,
    };
  }, [needing, pages, entries]);
}
