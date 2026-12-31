import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";

import { fetchHomeTerminals, killTerminal } from "../lib/api";
import { subscribeHomeShells } from "../lib/homeShells";
import { reportError } from "../lib/toastBus";
import { freeHomeIndex } from "../lib/pairedShells";
import { usePagePanel } from "../lib/paneLayout";
import { HOME_OWNER, homeTabId, parseTerminalTabId } from "../lib/panes";
import type { SessionResponse } from "../lib/types";
import { dispatchFocusTerminal, setPendingTerminalFocus } from "../lib/terminalFocus";
import { useLatestReader } from "./useLatestRef";

/** Marks the panel's box, so its shortcut can tell whether focus is inside. */
export const PAGE_PANEL_ATTR = "data-page-terminal-panel";

interface Args {
  /** The Daemon offers the home terminal: it is writable and not in CityHall mode. */
  enabled: boolean;
  /** The current page has room for the panel and no Session docks of its own. */
  onPage: boolean;
  /** The Session list is read in full, so a Session missing from it is trashed or gone. */
  listed: boolean;
  /** The listed Sessions by id, trashed ones included once Trash was opened. */
  sessions: ReadonlyMap<string, Pick<SessionResponse, "trashed_at">>;
  /** Holds the Sessions a list read has shown; one just created here is not among them yet. */
  observedById: Readonly<Record<string, unknown>>;
}

/** The home terminal and the panel that shows it on every page without a Session. */
export function useHomeTerminal({ enabled, onPage, listed, sessions, observedById }: Args) {
  const { panel, currentTabs, show, hide, hideIfUnchanged, closeTab } = usePagePanel();
  const [running, setRunning] = useState<number[]>([]);
  const tabAvailable = useCallback(
    (id: string) => {
      const { sessionId } = parseTerminalTabId(id)!;
      if (sessionId === HOME_OWNER) return enabled;
      const session = sessions.get(sessionId);
      return !!session && !session.trashed_at;
    },
    [enabled, sessions],
  );
  const latestAvailable = useLatestReader(tabAvailable);
  const mounted = useRef(true);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const refresh = useCallback(async () => {
    const shells = await fetchHomeTerminals();
    if (shells && mounted.current) setRunning(shells);
    return shells;
  }, []);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  // Another browser may have left shells running.
  useEffect(() => {
    if (!enabled) return;
    void refresh();
    return subscribeHomeShells(() => void refresh());
  }, [enabled, refresh]);

  const tabs = useMemo(() => panel.tabs.filter(tabAvailable), [panel.tabs, tabAvailable]);
  const active = panel.active && tabs.includes(panel.active) ? panel.active : (tabs[0] ?? null);
  const shown = enabled && onPage && panel.open && tabs.length > 0;

  // Tabs whose Session a read holds now, or which the Daemon told this browser is trashed.
  const held = useMemo(
    () =>
      panel.tabs.filter((id) => {
        const { sessionId } = parseTerminalTabId(id)!;
        return !!observedById[sessionId] || !!sessions.get(sessionId)?.trashed_at;
      }),
    [panel.tabs, observedById, sessions],
  );
  // Closes with the last tab, or a restored Session would open it. The list can be older than a tab of a new or restored
  // Session, so only a panel that had a tab closes, and only once a read has held the Session of each one left or
  // this browser trashed it.
  const hadTab = useRef(true);
  const seen = useRef(new Set(panel.tabs));
  useEffect(() => {
    /* eslint-disable react-you-might-not-need-an-effect/no-event-handler -- the list is polled */
    for (const id of held) seen.current.add(id);
    if (tabs.length > 0) hadTab.current = true;
    if (!enabled || !listed) return;
    if (tabs.length === 0 && panel.tabs.every((id) => seen.current.has(id))) {
      // After a change from another browser tab, the next read judges again.
      if (panel.open && hadTab.current && !hideIfUnchanged()) return;
      hadTab.current = false;
    }
    /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */
  }, [enabled, listed, held, panel, tabs, hideIfUnchanged]);

  /** Shows and focuses `tabId`; without one, the tab shown last, once "This computer" is among them. A shell that
   *  `remounts` takes focus once it is back. */
  const open = (tabId?: string, remounts = false) => {
    const hasHome = tabs.some((id) => parseTerminalTabId(id)?.sessionId === HOME_OWNER);
    const target = tabId ?? (hasHome && active ? active : homeTabId());
    const { sessionId, index } = parseTerminalTabId(target)!;
    if (shown && active === target && !remounts) {
      dispatchFocusTerminal("paired", index, sessionId);
      return;
    }
    setPendingTerminalFocus("paired", index, sessionId);
    show(target);
  };

  return {
    running,
    refresh,
    tabs,
    active,
    shown,
    open,
    toggle: () => (shown ? hide() : open()),
    /** The top bar's button for `toggle`. */
    toggleRef,
    /** The terminal shortcut: opens the panel and focuses it, or hides it when focus is already inside, which then
     *  goes to the top bar's button. */
    toggleFocus: () => {
      if (shown && document.activeElement?.closest(`[${PAGE_PANEL_ATTR}]`)) {
        toggleRef.current?.focus();
        hide();
      } else open();
    },
    /** Starts another shell. Asks the Daemon first, since another browser may have one this one never saw. */
    openNew: async () => {
      const shells = await refresh();
      if (!shells) {
        reportError("Could not open a new terminal: the server did not list the running ones.");
        return;
      }
      // Read after the answer: another click may have added a tab meanwhile.
      const inTabs = currentTabs().flatMap((id) => {
        const ref = parseTerminalTabId(id);
        return ref?.sessionId === HOME_OWNER ? [ref.index] : [];
      });
      const index = freeHomeIndex([...shells, ...inTabs]);
      if (index === null) reportError("No more terminals can be opened. Close one first.");
      else open(homeTabId(index));
    },
    /** Shell 0 of any owner only hides; the others end with their tab, which stays if the Daemon refuses. Focus that
     *  goes with the tab moves to the one in its place, or to the top bar's button after the last. */
    close: async (tabId: string) => {
      const { sessionId, index } = parseTerminalTabId(tabId)!;
      if (index >= 1 && !(await killTerminal(sessionId, index))) return;
      // Read after the answer: a Session may have been trashed or restored meanwhile.
      const available = latestAvailable();
      const at = currentTabs().filter(available).indexOf(tabId);
      const focused = document.activeElement;
      flushSync(() => closeTab(tabId, available));
      if (focused?.isConnected) return;
      const left = [...document.querySelectorAll<HTMLElement>(`[${PAGE_PANEL_ATTR}] [role=tab]`)];
      (left.at(Math.min(at, left.length - 1)) ?? toggleRef.current)?.focus();
    },
    activate: show,
  };
}
