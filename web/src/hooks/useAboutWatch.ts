import { useCallback, useEffect, useRef, useState } from "react";
import { fetchAbout, type ReplacedBinaryStatus, type ServerAbout } from "../lib/api";
import { onDaemonChanged } from "../lib/connectionState";
import { currentWebBuildId, isWebUpdateAvailable } from "../lib/webBuildId";

// Re-check cadence floor. Visibility flips can arrive in bursts (iOS
// fires several when a PWA resumes); one /api/about per window is plenty.
const CHECK_THROTTLE_MS = 30_000;
const POLL_MS = 60_000;
const RESTART_POLL_MS = 2_000;
const READ_DEADLINE_MS = 10_000;

export interface AboutWatch {
  /** The Daemon's version once it serves a newer dashboard bundle than this page loaded, else null. */
  dashboardVersion: string | null;
  replaced: { status: ReplacedBinaryStatus; daemonVersion: string; restartable: boolean } | null;
  /** This page asked for a restart that has not ended yet. */
  restartRequested: boolean;
  restartAccepted(): void;
  /** Re-reads About now; resolves with the newest answer applied once it settles, or null when that read failed. */
  refresh(): Promise<ServerAbout | null>;
}

function sameReplacementStatus(previous: ReplacedBinaryStatus, current: ReplacedBinaryStatus): boolean {
  // The replacement report is a flat JSON object, not a cursor: its fields can change under the same report ID.
  const keys = Object.keys(current) as (keyof ReplacedBinaryStatus)[];
  return (
    keys.length === Object.keys(previous).length &&
    keys.every((key) => Object.hasOwn(previous, key) && previous[key] === current[key])
  );
}

export function useAboutWatch(): AboutWatch {
  const [updatedTo, setUpdatedTo] = useState<string | null>(null);
  const [replaced, setReplaced] = useState<AboutWatch["replaced"]>(null);
  const publishedReplacement = useRef<AboutWatch["replaced"]>(null);
  const [restartRequested, setRestartRequestedState] = useState(false);
  const restartRequestedRef = useRef(false);
  const lastCheckRef = useRef(0);
  const newestReadRef = useRef(0);
  const newestReadingRef = useRef<Promise<ServerAbout | null>>(Promise.resolve(null));
  const readRef = useRef<(force: boolean) => Promise<ServerAbout | null>>(() => Promise.resolve(null));

  const setRestartRequested = useCallback((value: boolean) => {
    restartRequestedRef.current = value;
    setRestartRequestedState(value);
  }, []);

  useEffect(() => {
    const ownId = currentWebBuildId();
    let cancelled = false;

    const apply = async (id: number): Promise<ServerAbout | null> => {
      const answer = await fetchAbout(AbortSignal.timeout(READ_DEADLINE_MS));
      if (cancelled) return null;
      if (id !== newestReadRef.current) return newestReadingRef.current;
      if (!answer) return null;
      const status = answer.replaced_binary;
      const published = publishedReplacement.current;
      if (status) {
        const restartable = !answer.read_only && !answer.cityhall_mode;
        if (
          !published ||
          published.daemonVersion !== answer.version ||
          published.restartable !== restartable ||
          !sameReplacementStatus(published.status, status)
        ) {
          const next = { status, daemonVersion: answer.version, restartable };
          publishedReplacement.current = next;
          setReplaced(next);
        }
      } else if (published) {
        publishedReplacement.current = null;
        setReplaced(null);
      }
      if (restartRequestedRef.current && !status?.restarting) setRestartRequested(false);
      // Vite dev server (no hashed entry): nothing to compare.
      if (ownId && isWebUpdateAvailable(ownId, answer.web_build_id)) {
        setUpdatedTo(answer.version);
      }
      return answer;
    };
    const read = (force: boolean) => {
      const now = Date.now();
      if (!force && now - lastCheckRef.current < CHECK_THROTTLE_MS) return Promise.resolve(null);
      lastCheckRef.current = now;
      const reading = apply(++newestReadRef.current);
      newestReadingRef.current = reading;
      return reading;
    };
    readRef.current = read;

    const onVisibility = () => {
      if (document.visibilityState === "visible") void read(false);
    };
    const onOnline = () => void read(false);
    // A failed dynamic import means the chunk this page wants no longer exists on the server: the bundle changed
    // underneath us.
    const onPreloadError = () => void read(true);

    void read(true);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("online", onOnline);
    window.addEventListener("vite:preloadError", onPreloadError);
    // A reconnect or a new Daemon epoch: the Daemon may have restarted and serve a new bundle.
    const offDaemonChanged = onDaemonChanged(() => void read(true));
    const poll = window.setInterval(() => {
      if (document.visibilityState === "visible") void read(true);
    }, POLL_MS);
    return () => {
      cancelled = true;
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("online", onOnline);
      window.removeEventListener("vite:preloadError", onPreloadError);
      offDaemonChanged();
      window.clearInterval(poll);
    };
  }, [setRestartRequested]);

  const restarting = restartRequested || replaced?.status.restarting === true;
  useEffect(() => {
    if (!restarting) return;
    let stopped = false;
    let timer = 0;
    const poll = async () => {
      if (document.visibilityState === "visible") await readRef.current(true);
      if (!stopped) timer = window.setTimeout(poll, RESTART_POLL_MS);
    };
    timer = window.setTimeout(poll, RESTART_POLL_MS);
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [restarting]);

  const restartAccepted = useCallback(() => {
    setRestartRequested(true);
    void readRef.current(true);
  }, [setRestartRequested]);

  const refresh = useCallback(() => readRef.current(true), []);

  return { dashboardVersion: updatedTo, replaced, restartRequested, restartAccepted, refresh };
}
