import { useEffect, useState } from "react";
import { useLatestRef } from "./useLatestRef";
import { noteApprovalChime, playSoundFor } from "../lib/soundPlayer";

// The WS replays stored events on connect; don't chime for approvals that were already pending.
const REPLAY_QUIET_MS = 1500;

// The chime only mounts for the session whose view is open, so that session is the active one. `muted` (a hidden
// session) plays nothing but keeps counting, so unhiding starts no new replay window.
export function useApprovalSound(pendingCount: number, sessionId?: string, muted = false): void {
  const mutedRef = useLatestRef(muted);
  const [trackedPendingCount, setTrackedPendingCount] = useState(pendingCount);
  const [quietPeriodDone, setQuietPeriodDone] = useState(false);
  const [playbackToken, setPlaybackToken] = useState(0);

  useEffect(() => {
    const timer = setTimeout(() => {
      setQuietPeriodDone(true);
    }, REPLAY_QUIET_MS);
    return () => clearTimeout(timer);
  }, []);

  useEffect(() => {
    if (playbackToken === 0) return;
    // Once this unmounts, `mutedRef` no longer follows the session, so a chime still loading must not start.
    let cancelled = false;
    const timer = setTimeout(() => {
      if (mutedRef.current) return;
      void playSoundFor("approval", {
        sessionIds: sessionId ? [sessionId] : [],
        activeSessionId: () => sessionId ?? null,
        wanted: () => !cancelled && !mutedRef.current,
      }).then((played) => {
        if (played && sessionId) noteApprovalChime(sessionId);
      });
    }, 0);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [playbackToken, sessionId, mutedRef]);

  if (pendingCount !== trackedPendingCount) {
    if (trackedPendingCount === 0 && pendingCount !== 0 && quietPeriodDone && !muted) {
      setPlaybackToken((t) => t + 1);
    }
    setTrackedPendingCount(pendingCount);
  }
}
