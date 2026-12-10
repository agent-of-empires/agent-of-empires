import { useCallback, useEffect, useRef, useState } from "react";
import { fetchSetup, updateSetup, type SetupStatus } from "../lib/api";
import { onSettingsChanged } from "../lib/settingsEvents";
import { reportError } from "../lib/toastBus";

/**
 * First-run status for writable dashboards. `undefined` while loading; `null` when
 * first run doesn't apply (read-only, CityHall) or the read failed, which callers
 * treat as finished.
 * `enabled` is `null` until `/api/about` answers. A first read that outlasts
 * the deadline counts as failed; a later failed read keeps the last status.
 */
export const SETUP_READ_DEADLINE_MS = 10_000;

/** Outlasts the Daemon's cached agent probes (60 s for an absent Agent, 30 s for the bundled one). */
export const AGENT_RECHECK_MS = 65_000;

export function useSetupStatus(enabled: boolean | null) {
  const [status, setStatus] = useState<SetupStatus | null | undefined>(undefined);

  // Every read takes a number; only the newest one may set status or end the first-read deadline.
  const seq = useRef<{ latest: number; deadline?: ReturnType<typeof setTimeout> }>({ latest: 0 });

  const refresh = useCallback(async () => {
    const id = ++seq.current.latest;
    const next = await fetchSetup();
    if (id === seq.current.latest) {
      clearTimeout(seq.current.deadline);
      setStatus((prev) => next ?? prev ?? null);
    }
    return next;
  }, []);

  useEffect(() => {
    if (!enabled) return;
    const reads = seq.current;
    reads.deadline = setTimeout(() => {
      reads.latest++;
      setStatus((prev) => (prev === undefined ? null : prev));
    }, SETUP_READ_DEADLINE_MS);
    void refresh();
    // A custom Agent saved in Settings can change `agent_installed`.
    const unsubscribe = onSettingsChanged(() => void refresh());
    return () => {
      clearTimeout(reads.deadline);
      reads.latest++;
      unsubscribe();
    };
  }, [enabled, refresh]);

  // An Agent installed in a terminal meanwhile is only seen on a new read. The Daemon may
  // answer from a cached probe, so a return to the tab also reads once more after it expires.
  const waitingOnAgent = !!enabled && !!status && !status.finished && !status.agent_installed;
  useEffect(() => {
    if (!waitingOnAgent) return;
    let recheck: ReturnType<typeof setTimeout> | undefined;
    const onVisible = () => {
      clearTimeout(recheck);
      if (document.visibilityState !== "visible") return;
      void refresh();
      recheck = setTimeout(() => void refresh(), AGENT_RECHECK_MS);
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      clearTimeout(recheck);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [waitingOnAgent, refresh]);

  return { status: enabled === false ? null : status, refresh };
}

/**
 * First run opens the New Session form once and records that setup is done, so neither
 * surface asks again. True until the form opens; a failed save is reported, not retried.
 */
export function useFirstSessionOpen(opens: boolean, open: () => void, refresh: () => Promise<unknown>): boolean {
  const startedRef = useRef(false);
  const opensRef = useRef(opens);
  const [opened, setOpened] = useState(false);
  useEffect(() => {
    opensRef.current = opens;
  }, [opens]);
  // A status read, not a user event, makes first run due.
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (!opens || startedRef.current) return;
    startedRef.current = true;
    // Off the effect body, as the tips auto-pop does, and never cancelled: the ref makes it one-shot.
    requestAnimationFrame(() => {
      // Left the dashboard root before the frame: due again on the next visit.
      if (!opensRef.current) {
        startedRef.current = false;
        return;
      }
      setOpened(true);
      open();
      // Saved only once the form opens, which a background tab holds back.
      void updateSetup({ finished: true }).then((result) => {
        if (result.ok) void refresh();
        else reportError(result.message ?? "Couldn't record that setup is done, so this form opens again next time.");
      });
    });
  }, [opens, open, refresh]);
  return opens && !opened;
}
