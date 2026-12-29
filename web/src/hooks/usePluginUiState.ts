import { useCallback, useEffect, useRef, useState } from "react";
import {
  fetchPluginUiState,
  type PluginPage,
  type PluginUiEntry,
  type PluginUiNotification,
  type PluginUiState,
} from "../lib/api";
import { onDaemonChanged } from "../lib/connectionState";
import { phoneApp } from "../lib/phoneApp";
import { reportError, reportInfo, reportOpenLink } from "../lib/toastBus";

const POLL_INTERVAL = 3000;
const BOOST_INTERVAL = 500;
const BOOST_MS = 15000;
// A request that never settles would park the poll loop forever.
const REQUEST_TIMEOUT_MS = 15_000;

function toast(n: PluginUiNotification): void {
  const message = n.body ? `${n.title}: ${n.body}` : n.title;
  const failing = n.tone === "danger" || n.tone === "warn";
  if (n.href) {
    reportOpenLink(message, n.href);
  } else if (n.link) {
    reportOpenLink(message, n.link, failing ? "error" : "info");
  } else if (failing) {
    reportError(message);
  } else {
    reportInfo(message);
  }
}

const REFRESH_INDICATOR_DELAY = 250;

// Most polls repeat the last snapshot; keeping the identity spares every context consumer a re-render.
function keepIfEqual<T>(prev: T, next: T): T {
  return JSON.stringify(prev) === JSON.stringify(next) ? prev : next;
}

export function usePluginUiState() {
  const [entries, setEntries] = useState<PluginUiEntry[]>([]);
  const [revisions, setRevisions] = useState<Record<string, Record<string, number>>>({});
  const [generation, setGeneration] = useState(0);
  const [registryRevision, setRegistryRevision] = useState(0);
  const [configRevision, setConfigRevision] = useState(0);
  // `null` until the first snapshot, so a deep link waits instead of reporting an unknown page.
  const [pages, setPages] = useState<PluginPage[] | null>(null);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const lastNotifySeqRef = useRef<number | null>(null);
  const pokeRef = useRef<() => void>(() => {});
  const readRef = useRef<() => Promise<PluginUiState | null>>(async () => null);

  useEffect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    let slowTimer: ReturnType<typeof setTimeout> | null = null;
    let inFlight = false;
    let boostUntil = 0;
    let outage = false;
    let toldApp: number | undefined;
    let lastRevisions: Record<string, Record<string, number>> = {};
    let shown = 0;
    let askAgain = false;

    const apply = (notifications: PluginUiNotification[]) => {
      const maxSeq = notifications.reduce((m, n) => Math.max(m, n.seq), 0);
      const seen = lastNotifySeqRef.current;
      // Seed on first snapshot, and re-seed after a daemon restart resets seqs.
      if (seen === null || maxSeq < seen) {
        lastNotifySeqRef.current = maxSeq;
        return;
      }
      for (const n of notifications) {
        if (n.seq > seen) toast(n);
      }
      lastNotifySeqRef.current = Math.max(seen, maxSeq);
    };

    const scheduleNext = () => {
      if (cancelled) return;
      const delay = askAgain ? 0 : Date.now() < boostUntil ? BOOST_INTERVAL : POLL_INTERVAL;
      askAgain = false;
      timer = setTimeout(() => void tick(), delay);
    };

    // Reads that overlap can be answered in either order. So one counts only if no other was shown since it was asked
    // for (`before`), and the poll asks again at once.
    const show = (state: PluginUiState, before: number) => {
      if (cancelled) return;
      if (shown !== before) {
        askAgain = true;
        if (inFlight) return;
        if (timer) clearTimeout(timer);
        scheduleNext();
        return;
      }
      shown += 1;
      const nextRevisions = state.revisions ?? {};
      // The daemon restarts its revision counters at zero, so after an outage or a step back equal numbers no longer mean unchanged content.
      const wentBack = Object.entries(lastRevisions).some(([plugin, scopes]) =>
        Object.entries(scopes).some(([scope, rev]) => (nextRevisions[plugin]?.[scope] ?? -1) < rev),
      );
      if (outage || wentBack) setGeneration((g) => g + 1);
      outage = false;
      lastRevisions = nextRevisions;
      setEntries((prev) => keepIfEqual(prev, state.entries));
      setRevisions((prev) => keepIfEqual(prev, nextRevisions));
      setRegistryRevision(state.registry_revision ?? 0);
      setConfigRevision(state.config_revision ?? 0);
      setPages((prev) => keepIfEqual(prev, state.pages ?? []));
      const needsYou = state.needs_you;
      if (needsYou && needsYou.at !== toldApp) {
        toldApp = needsYou.at;
        phoneApp()?.setCount?.(needsYou.count, needsYou.at);
      }
      apply(state.notifications);
    };

    // Recursive setTimeout so polls never overlap.
    const tick = async () => {
      if (inFlight) return; // a poke during an in-flight fetch; scheduleNext re-fires
      inFlight = true;
      slowTimer = setTimeout(() => {
        if (!cancelled) setIsRefreshing(true);
      }, REFRESH_INDICATOR_DELAY);
      try {
        const before = shown;
        const state = await fetchPluginUiState({ signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
        if (state) show(state, before);
        else if (shown === before) outage = true;
      } finally {
        if (slowTimer) clearTimeout(slowTimer);
        inFlight = false;
        if (!cancelled) {
          setIsRefreshing(false);
          scheduleNext();
        }
      }
    };

    readRef.current = async () => {
      const before = shown;
      const state = await fetchPluginUiState();
      if (state) show(state, before);
      return state;
    };
    pokeRef.current = () => {
      boostUntil = Date.now() + BOOST_MS;
      if (inFlight) return; // the in-flight fetch's scheduleNext picks up the boost
      if (timer) clearTimeout(timer);
      void tick();
    };

    // A restart can fall between two polls, or a retried poll can hide it. One this poll already showed loads an
    // open pane a second time, which is harmless; skipping that could leave the pane stale.
    const offDaemonChanged = onDaemonChanged((restarted) => {
      if (restarted) outage = true;
    });

    void tick();
    return () => {
      cancelled = true;
      offDaemonChanged();
      pokeRef.current = () => {};
      if (timer) clearTimeout(timer);
      if (slowTimer) clearTimeout(slowTimer);
    };
  }, []);

  const poke = useCallback(() => pokeRef.current(), []);
  const read = useCallback(() => readRef.current(), []);

  return { entries, revisions, generation, registryRevision, configRevision, pages, isRefreshing, poke, read };
}
