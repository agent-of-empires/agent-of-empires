import { useState, type Dispatch } from "react";
import type { AcpState, EstablishmentRevision } from "../../lib/acpTypes";
import { cancelledRetry, canRetireRetry, type Action } from "./reducer";
import type { SessionStopAttempt } from "../useSessions";

interface RetryEpisode {
  sessionId: string;
  epoch: number;
  runtimeEpoch?: string | null;
  nonStoppedSeen: boolean;
  stopAttemptId: number;
  cancelledBy?: number;
  priorPendingStopId?: number;
  priorStoppedSeen?: boolean;
  priorNonStoppedSeen?: boolean;
  locallyRetired?: string;
  stoppedGeneration?: number;
  // Preserve the last pending constructor across revocation before the Stop row arrives.
  pendingRevision?: EstablishmentRevision;
  recovery?: {
    stoppedGeneration: number | undefined;
    revision: EstablishmentRevision;
    stopAttemptId?: number;
  };
}

/** A stale Stopped row predating a Retry is not the replacement stopping. */
export function useRetryStop(
  sessionId: string | null,
  sessionStopped: boolean | undefined,
  state: AcpState,
  dispatch: Dispatch<Action>,
  runtimeEpoch?: string | null,
  stopAttempt?: SessionStopAttempt,
  sessionGeneration?: number,
) {
  const [observed, setObserved] = useState<RetryEpisode | null>(null);
  const retrying = sessionId !== null && state.restartInFlight && state.retriedError !== null;
  const sameSession = observed !== null && observed.sessionId === sessionId;
  // The generation only attests a Stop when the corresponding full server row is accepted.
  const stoppedGeneration =
    sessionStopped === true && typeof sessionGeneration === "number" && Number.isSafeInteger(sessionGeneration)
      ? sessionGeneration
      : undefined;
  const currentPendingRevision =
    state.nativeSnapshotSeq !== null && state.promptWakeEligible && state.establishmentRevision !== null
      ? state.establishmentRevision
      : undefined;
  const currentSettled =
    state.nativeSnapshotSeq !== null && !state.promptWakeEligible && state.establishmentRevision === null;
  const pendingRevision = currentPendingRevision ?? (currentSettled ? undefined : observed?.pendingRevision);
  if (sameSession && observed.locallyRetired !== undefined) {
    // A current pending Native receipt can arrive after the row that appeared to retire Retry.
    // Keep only the local diagnostic, never restore its old acknowledgement epoch.
    if (
      !retrying &&
      observed.runtimeEpoch === runtimeEpoch &&
      // A newer non-stopped row is a new lifecycle, not evidence about the retired Retry.
      sessionStopped !== false &&
      (sessionStopped !== true ||
        observed.stoppedGeneration === undefined ||
        stoppedGeneration === observed.stoppedGeneration) &&
      state.restartEpoch === observed.epoch + 1 &&
      state.startupError === null &&
      state.retriedError === null
    ) {
      if (
        state.nativeSnapshotSeq !== null &&
        !state.connectionReady &&
        state.connectionUnavailable === null &&
        !state.workerStopped &&
        state.promptWakeEligible &&
        state.establishmentRevision !== null
      ) {
        setObserved({
          ...observed,
          epoch: state.restartEpoch,
          nonStoppedSeen: false,
          stopAttemptId: stopAttempt?.id ?? 0,
          locallyRetired: undefined,
          stoppedGeneration: undefined,
          pendingRevision: state.establishmentRevision,
          // The accepted Stop generation still belongs to this episode while the row is unknown.
          // A later definitive row must match before the recovery can spend it.
          recovery:
            observed.stoppedGeneration !== undefined
              ? { stoppedGeneration: observed.stoppedGeneration, revision: state.establishmentRevision }
              : undefined,
        });
        dispatch({ kind: "retry_pending_restore", epoch: state.restartEpoch, retriedError: observed.locallyRetired });
      }
      return;
    }
  }
  if (!retrying) {
    // A cancelled spawn can return its 409 before the Stop commits. Preserve the refusal
    // until the very same local Stop has a covering, versioned Stopped row.
    if (
      sameSession &&
      observed.runtimeEpoch === runtimeEpoch &&
      state.restartEpoch === observed.epoch + 1 &&
      cancelledRetry(state) &&
      stopAttempt &&
      stopAttempt.runtimeEpoch !== null &&
      stopAttempt.runtimeEpoch === runtimeEpoch &&
      stopAttempt.id > observed.stopAttemptId &&
      (observed.cancelledBy === undefined || observed.cancelledBy === stopAttempt.id)
    ) {
      // A pending native constructor can outlive the cancellation and the Stop row.
      // Only that exact constructor settling under this generation can spend the receipt.
      const held = observed.recovery;
      const revision = state.establishmentRevision;
      const expected = held?.revision ?? observed.pendingRevision;
      if (
        ((stopAttempt.confirmed || held) && (sessionStopped === false || state.connectionReady)) ||
        (held && sessionStopped === true && held.stoppedGeneration !== stoppedGeneration) ||
        (expected !== undefined && revision !== null && JSON.stringify(expected) !== JSON.stringify(revision))
      ) {
        setObserved(null);
        return;
      }
      // Keep the first constructor bound to this cancellation through a missing row,
      // a disconnect or a settlement before the Stop acknowledgement arrives.
      if (!stopAttempt.confirmed || sessionStopped === undefined || state.connectionUnavailable !== null) {
        if (observed.cancelledBy === undefined || (!observed.pendingRevision && currentPendingRevision)) {
          setObserved({
            ...observed,
            cancelledBy: stopAttempt.id,
            pendingRevision: observed.pendingRevision ?? currentPendingRevision,
          });
        }
        return;
      }
      if (held && state.nativeSnapshotSeq === null) return;
      if (pendingRevision !== undefined) {
        if (stoppedGeneration === undefined) return;
        if (!held)
          setObserved({
            ...observed,
            cancelledBy: stopAttempt.id,
            recovery: { stoppedGeneration, revision: pendingRevision },
          });
        return;
      }
      if (canRetireRetry(state) && (!held || (!state.promptWakeEligible && revision === null))) {
        setObserved({
          ...observed,
          epoch: state.restartEpoch,
          locallyRetired: state.retriedError!,
          stoppedGeneration,
          recovery: undefined,
        });
        dispatch({ kind: "retry_stopped", epoch: state.restartEpoch, cancelled: true });
        return;
      }
      // A raw context reset can clear the revision before the next projection.
      // Keep the Stop receipt while only one of the two pending signals has cleared.
      if (held) return;
    }
    if (observed) setObserved(null);
    return;
  }
  if (!sameSession || observed.epoch !== state.restartEpoch) {
    setObserved({
      sessionId,
      epoch: state.restartEpoch,
      runtimeEpoch,
      nonStoppedSeen: sessionStopped === false && stopAttempt?.confirmed !== false,
      stopAttemptId: stopAttempt?.id ?? 0,
      priorPendingStopId: stopAttempt?.confirmed === false ? stopAttempt.id : undefined,
      priorNonStoppedSeen: stopAttempt?.confirmed === false && sessionStopped === false,
      pendingRevision: currentPendingRevision,
    });
    return;
  }
  // A new daemon's rows cannot retire a Retry from the previous daemon, even before ACP reconnects.
  if (observed.runtimeEpoch !== runtimeEpoch) return;
  if (observed.recovery) {
    const { stoppedGeneration: retiredGeneration, revision } = observed.recovery;
    if (
      sessionStopped === false ||
      (sessionStopped === true && stoppedGeneration !== retiredGeneration) ||
      (state.establishmentRevision !== null && JSON.stringify(state.establishmentRevision) !== JSON.stringify(revision))
    ) {
      // A newer lifecycle or a different constructor cannot spend this earlier Stop evidence.
      setObserved({
        ...observed,
        recovery: undefined,
        nonStoppedSeen: sessionStopped === false,
        stopAttemptId: Math.max(observed.stopAttemptId, observed.recovery.stopAttemptId ?? 0),
      });
      return;
    }
    if (
      stoppedGeneration !== undefined &&
      stoppedGeneration === retiredGeneration &&
      state.nativeSnapshotSeq !== null &&
      state.establishmentRevision === null &&
      !state.promptWakeEligible &&
      canRetireRetry(state)
    ) {
      // The same constructor has now retired under a current receipt. Spend the same stopped
      // row once, without leaving another marker that could revive its old Retry.
      setObserved(null);
      dispatch({ kind: "retry_stopped", epoch: state.restartEpoch });
    }
    // Losing the channel clears its fields, not the constructor. Only a current
    // receipt for the same stopped generation can spend this held Stop evidence.
    return;
  }
  if (JSON.stringify(observed.pendingRevision) !== JSON.stringify(pendingRevision)) {
    setObserved({ ...observed, pendingRevision });
    return;
  }
  // An older Stop can still commit after the user retries. Its own non-Stopped → Stopped
  // transition belongs to the old attempt, not to this Retry.
  if (observed.priorPendingStopId !== undefined) {
    // The failed request was removed without supplying any Stop evidence.
    if (!stopAttempt) {
      setObserved({
        ...observed,
        priorPendingStopId: undefined,
        priorNonStoppedSeen: undefined,
        nonStoppedSeen:
          sessionStopped === false ||
          (sessionStopped === undefined && observed.priorNonStoppedSeen === true && !observed.priorStoppedSeen),
      });
      return;
    }
    if (sessionStopped === true && !observed.priorStoppedSeen) {
      setObserved({ ...observed, priorStoppedSeen: true, priorNonStoppedSeen: undefined });
      return;
    }
    if (observed.priorStoppedSeen && sessionStopped === false) {
      setObserved({ ...observed, priorPendingStopId: undefined, priorNonStoppedSeen: undefined, nonStoppedSeen: true });
      return;
    }
    if (sessionStopped === false && !observed.priorNonStoppedSeen) {
      setObserved({ ...observed, priorNonStoppedSeen: true });
      return;
    }
    if (!stopAttempt.confirmed || stopAttempt.id <= observed.priorPendingStopId) return;
  }
  if (sessionStopped === false && !observed.nonStoppedSeen) {
    setObserved({ ...observed, nonStoppedSeen: true });
    return;
  }
  // A cursor-fenced receipt from a Stop initiated during this Retry also proves the transition when polls missed it.
  const confirmedStop =
    stopAttempt?.confirmed === true &&
    stopAttempt.runtimeEpoch !== null &&
    stopAttempt.runtimeEpoch === runtimeEpoch &&
    stopAttempt.id > observed.stopAttemptId;
  if (sessionStopped === true && (observed.nonStoppedSeen || confirmedStop)) {
    if (pendingRevision !== undefined) {
      // The Stop row is real, but its constructor still owns wake. Bind the proof
      // before a disconnect can revoke the current Native receipt.
      const localStopId =
        stopAttempt && stopAttempt.runtimeEpoch === runtimeEpoch && stopAttempt.id > observed.stopAttemptId
          ? stopAttempt.id
          : undefined;
      setObserved({
        ...observed,
        nonStoppedSeen: false,
        cancelledBy: localStopId,
        recovery: {
          stoppedGeneration,
          revision: pendingRevision,
          stopAttemptId: localStopId,
        },
      });
      return;
    }
    if (canRetireRetry(state)) {
      setObserved({ ...observed, locallyRetired: state.retriedError!, stoppedGeneration, recovery: undefined });
      dispatch({ kind: "retry_stopped", epoch: state.restartEpoch });
    }
  }
}
