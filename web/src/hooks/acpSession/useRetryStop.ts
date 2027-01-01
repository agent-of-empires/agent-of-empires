import { useState, useSyncExternalStore, type Dispatch } from "react";
import type { AcpState, EstablishmentRevision } from "../../lib/acpTypes";
import type { RuntimeCursor } from "../../lib/api";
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
  priorRequest?: SessionStopAttempt["request"];
  priorStoppedSeen?: boolean;
  priorNonStoppedSeen?: boolean;
  priorNonStoppedRow?: { cursor: RuntimeCursor; generation: number };
  priorSettlement?: SessionStopAttempt["settled"];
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

const noReply = () => undefined;
const noSubscription = () => () => {};

/** A stale Stopped row predating a Retry is not the replacement stopping. */
export function useRetryStop(
  sessionId: string | null,
  sessionStopped: boolean | undefined,
  state: AcpState,
  dispatch: Dispatch<Action>,
  runtimeEpoch?: string | null,
  stopAttempt?: SessionStopAttempt,
  sessionGeneration?: number,
  sessionCursor?: RuntimeCursor,
) {
  const [observed, setObserved] = useState<RetryEpisode | null>(null);
  const priorReply = useSyncExternalStore(
    observed?.priorRequest?.subscribe ?? noSubscription,
    observed?.priorRequest?.getReply ?? noReply,
    noReply,
  );
  const retrying = sessionId !== null && state.restartInFlight && state.retriedError !== null;
  const sameSession = observed !== null && observed.sessionId === sessionId;
  // The generation only attests a Stop when the corresponding full server row is accepted.
  const stoppedGeneration =
    sessionStopped === true && typeof sessionGeneration === "number" && Number.isSafeInteger(sessionGeneration)
      ? sessionGeneration
      : undefined;
  const pendingStop =
    stopAttempt?.confirmed === false && stopAttempt.settled === undefined && stopAttempt.runtimeEpoch === runtimeEpoch;
  const nonStoppedRow =
    sessionStopped === false &&
    sessionCursor &&
    sessionCursor.epoch === runtimeEpoch &&
    typeof sessionGeneration === "number" &&
    Number.isSafeInteger(sessionGeneration)
      ? { cursor: sessionCursor, generation: sessionGeneration }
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
      !stopAttempt.settled &&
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
      nonStoppedSeen: sessionStopped === false && !pendingStop,
      stopAttemptId: stopAttempt?.id ?? 0,
      priorPendingStopId: pendingStop ? stopAttempt?.id : undefined,
      priorRequest: pendingStop ? stopAttempt?.request : undefined,
      priorNonStoppedSeen: pendingStop && sessionStopped === false,
      priorNonStoppedRow: pendingStop ? nonStoppedRow : undefined,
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
    const samePrior =
      stopAttempt !== undefined &&
      stopAttempt.id === observed.priorPendingStopId &&
      stopAttempt.runtimeEpoch === runtimeEpoch;
    // Another Stop may own the dashboard slot now. The older request can still settle
    // this Retry, but only a newer full row can show that its receipt is superseded.
    const displaced = !samePrior && priorReply?.kind === "received" ? priorReply.receipt : undefined;
    const covered =
      displaced &&
      displaced.cursor.epoch === runtimeEpoch &&
      sessionCursor &&
      sessionCursor.epoch === runtimeEpoch &&
      sessionCursor.revision > displaced.cursor.revision &&
      ((nonStoppedRow && nonStoppedRow.generation >= displaced.generation) ||
        (stoppedGeneration !== undefined && stoppedGeneration > displaced.generation));
    const settlement =
      (samePrior ? stopAttempt?.settled : undefined) ??
      observed.priorSettlement ??
      (priorReply?.kind === "refused" ? priorReply : undefined) ??
      (covered ? { kind: "superseded" as const, receipt: displaced } : undefined);
    const releasePrior = (nonStoppedSeen: boolean) =>
      setObserved({
        ...observed,
        priorPendingStopId: undefined,
        priorRequest: undefined,
        priorStoppedSeen: undefined,
        priorNonStoppedSeen: undefined,
        priorNonStoppedRow: undefined,
        priorSettlement: undefined,
        nonStoppedSeen,
      });
    if (settlement) {
      const witness = observed.priorNonStoppedRow;
      if (sessionStopped === undefined && (settlement.kind === "superseded" || witness !== undefined)) {
        // A metadata-only response cannot settle the transition. Wait for a full row.
        if (!observed.priorSettlement) setObserved({ ...observed, priorSettlement: settlement });
        return;
      }
      const orderedTransition =
        witness !== undefined &&
        witness.cursor.epoch === runtimeEpoch &&
        stoppedGeneration !== undefined &&
        stoppedGeneration >= witness.generation &&
        sessionCursor !== undefined &&
        sessionCursor.epoch === runtimeEpoch &&
        sessionCursor.revision > witness.cursor.revision;
      if (settlement.kind === "refused") {
        // The exact refusal excludes the old request. Only the rows can prove a Stop.
        releasePrior(
          sessionStopped === false ||
            orderedTransition ||
            (sessionStopped === undefined && observed.priorNonStoppedSeen === true && !observed.priorStoppedSeen),
        );
        return;
      }
      // A successful older Stop may itself own the transition unless its receipt predates it.
      const receipt = settlement.receipt;
      const predatesTransition =
        orderedTransition &&
        receipt.cursor.epoch === runtimeEpoch &&
        receipt.cursor.revision < witness.cursor.revision &&
        receipt.generation <= witness.generation &&
        stoppedGeneration > receipt.generation;
      releasePrior(sessionStopped === false || predatesTransition);
      return;
    }
    if (samePrior && stopAttempt?.confirmed && sessionStopped === false) {
      // This definite older Stop is already behind a fresh live row.
      releasePrior(true);
      return;
    }
    if (sessionStopped === true && !observed.priorStoppedSeen) {
      // Keep the witness until the precise older request is classified.
      setObserved({ ...observed, priorStoppedSeen: true });
      return;
    }
    if (
      sessionStopped === false &&
      (!observed.priorNonStoppedSeen ||
        observed.priorStoppedSeen ||
        (nonStoppedRow !== undefined &&
          (!observed.priorNonStoppedRow ||
            observed.priorNonStoppedRow.cursor.revision !== nonStoppedRow.cursor.revision ||
            observed.priorNonStoppedRow.generation !== nonStoppedRow.generation)))
    ) {
      setObserved({
        ...observed,
        priorStoppedSeen: false,
        priorNonStoppedSeen: true,
        priorNonStoppedRow: nonStoppedRow ?? observed.priorNonStoppedRow,
      });
      return;
    }
    // A missing, uncertain or differently settled attempt cannot release the old fence.
    if (
      !stopAttempt?.confirmed ||
      stopAttempt.runtimeEpoch !== runtimeEpoch ||
      stopAttempt.id <= observed.priorPendingStopId
    )
      return;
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
        stopAttempt &&
        !stopAttempt.settled &&
        stopAttempt.runtimeEpoch === runtimeEpoch &&
        stopAttempt.id > observed.stopAttemptId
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
