// Move to Trash, empty it, restore from it and retry an unfinished move.

import { useCallback, useRef } from "react";
import { clearMobileOptionBaseline } from "../../components/acp/mobileComposerOptions";
import { clearStoredComments } from "../../components/diff/comments/storage";
import { clearSessionDraft } from "../../lib/acpDrafts";
import { retryTrashSession, type SessionMutation } from "../../lib/api";
import { confirmFileEditRemoval } from "../../lib/fileEditGuard";
import { toastBus } from "../../lib/toastBus";
import {
  deleteWorkspaceSessions,
  hasPendingTrash,
  restoreSessions,
  trashRecoveryTargetIsCurrent,
  trashSessions,
  workspaceCleanupDefaults,
  type TrashRecoveryTarget,
} from "../../lib/trashActions";
import type { SessionResponse, SessionStatus, Workspace } from "../../lib/types";
import { clearAcpCache } from "../useAcpSession";

/** Drops what this browser keeps for a permanently deleted Session. */
export function purgeSessionLocalState(id: string) {
  clearAcpCache(id);
  clearSessionDraft(id);
  clearStoredComments(id);
  clearMobileOptionBaseline(id);
}

interface Deps {
  sessions: SessionResponse[];
  activeSessionId: string | null;
  setSessionStatus: (id: string, status: SessionStatus) => void;
  clearDeletingStatus: (sessions: SessionResponse[]) => void;
  applySession: (session: SessionResponse) => void;
  applySessionMutation: (mutation: SessionMutation) => void;
  leaveActiveSession: () => void;
  refreshSessions: () => void;
  runtimeEpoch: string | null;
  readOnly: boolean;
}

export function useTrashActions({
  sessions,
  activeSessionId,
  setSessionStatus,
  clearDeletingStatus,
  applySession,
  applySessionMutation,
  leaveActiveSession,
  refreshSessions,
  runtimeEpoch,
  readOnly,
}: Deps) {
  // Move-to-trash path (#2489): the safe default. Unlike permanent delete it
  // deliberately KEEPS the per-session acp cache, draft, and stored comments
  // so a restore is faithful; only purge clears them.
  const moveToTrash = useCallback(
    async (targets: SessionResponse[]) => {
      const ids = targets.map((s) => s.id);
      if (ids.length === 0 || !confirmFileEditRemoval(ids)) return;
      for (const id of ids) setSessionStatus(id, "Stopped");
      if (activeSessionId != null && ids.includes(activeSessionId)) leaveActiveSession();

      // The returned snapshot re-buckets each row into Trash immediately
      // instead of on the next poll. See trashSessions.
      await trashSessions(ids, {
        applySession,
        onError: (id) => setSessionStatus(id, "Error"),
        notify: toastBus.handler,
      });
    },
    [activeSessionId, applySession, leaveActiveSession, setSessionStatus],
  );

  // Keep shared-repository cleanup sequential.
  const emptyingTrashRef = useRef(false);
  const emptyTrash = useCallback(
    async (confirmed: Workspace[]) => {
      if (confirmed.length === 0 || emptyingTrashRef.current) return;
      if (!confirmFileEditRemoval(confirmed.flatMap((workspace) => workspace.sessions.map((s) => s.id)))) return;
      emptyingTrashRef.current = true;
      let anyFailed = false;
      let anyBusy = false;
      let anyKept = false;
      try {
        for (const ws of confirmed) {
          const result = await deleteWorkspaceSessions(
            ws.sessions,
            {
              ...workspaceCleanupDefaults(ws.sessions),
              force_delete: true,
              expected_trash: true,
            },
            activeSessionId,
            {
              setStatus: setSessionStatus,
              clearDeleting: clearDeletingStatus,
              purgeLocal: purgeSessionLocalState,
              navigateHome: leaveActiveSession,
              notify: null,
            },
          );
          const busy = (result.busy?.length ?? 0) > 0;
          anyBusy ||= busy;
          anyFailed ||= (!result.ok && !busy) || (result.failed?.length ?? 0) > 0;
          anyKept ||= (result.kept?.length ?? 0) > 0;
        }
      } finally {
        emptyingTrashRef.current = false;
      }
      toastBus.handler?.[anyFailed || anyBusy ? "error" : "info"](
        anyFailed
          ? anyBusy
            ? "Some trashed sessions could not be deleted, and some are busy with another operation; retry the busy ones when it finishes"
            : "Some trashed sessions could not be deleted"
          : anyBusy
            ? "Some trashed sessions are busy with another operation; retry when it finishes"
            : anyKept
              ? "Some selected sessions changed and were not deleted"
              : "Emptied trash",
      );
    },
    [activeSessionId, setSessionStatus, clearDeletingStatus, leaveActiveSession],
  );

  // Restore only the trashed sessions supplied by the recovery surface.
  const restore = useCallback(
    (sessionIds: string[]) => restoreSessions(sessionIds, { applySessionMutation, notify: toastBus.handler }),
    [applySessionMutation],
  );

  const retry = useCallback(
    async (target: TrashRecoveryTarget) => {
      if (
        readOnly ||
        !trashRecoveryTargetIsCurrent(
          sessions.find((session) => session.id === target.id),
          target,
          runtimeEpoch,
        )
      ) {
        toastBus.handler?.error("The Trash session changed. Reopen its recovery actions.");
        return;
      }
      const result = await retryTrashSession(target.id, target, target.epoch);
      if (result.outcome !== "committed") {
        toastBus.handler?.error(result.message ?? "Trash retry was not confirmed. Refresh before retrying.");
        refreshSessions();
        return;
      }
      applySessionMutation(result.mutation);
      if (hasPendingTrash(result.mutation.session)) {
        toastBus.handler?.error(
          result.message ?? "Trash remains unfinished. Its files and cleanup ownership are preserved.",
        );
      } else if (result.message) {
        toastBus.handler?.info(result.message);
      }
    },
    [readOnly, sessions, runtimeEpoch, applySessionMutation, refreshSessions],
  );

  return { moveToTrash, emptyTrash, restore, retry };
}
