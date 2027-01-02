// Streamed chunks wait for the next frame, so a backlog costs one reducer pass and one render.

import type { Dispatch } from "react";
import { isChunkRow } from "../../lib/acpTypes";
import { acceptedControlSnapshot, type AcpReducerState, type Action } from "./reducer";

/** `requestAnimationFrame` does not run in a hidden page. */
export const FLUSH_FALLBACK_MS = 100;

export interface ActionBuffer {
  /** Applies what waits, then `action`, so the reducer sees every action in the order it was made. */
  dispatch: Dispatch<Action>;
  /** Buffers text-only updates. Action availability changes flush earlier updates and apply immediately. */
  receive: Dispatch<Action>;
  observeCommit: (state: AcpReducerState) => void;
  flush: () => void;
  drop: () => void;
}

function isTextOnly(action: Action, serverTurnActive: boolean): boolean {
  if (action.kind === "transcript_append") return isChunkRow(action.row);
  if (action.kind !== "frame") return false;
  const { event } = action.frame;
  return (
    typeof event === "object" && ("AgentMessageChunk" in event || (serverTurnActive && "AgentThoughtChunk" in event))
  );
}

/** All a snapshot says apart from where it was taken. Every other field counts, including ones added later. */
function controlKey({ state, unchanged }: Extract<Action, { kind: "reduced_state" }>): string {
  return JSON.stringify([{ ...state, last_seq: 0, updated_at: 0, thinking: !!state.thinking }, unchanged]);
}

export function createActionBuffer(apply: Dispatch<Action>): ActionBuffer {
  let pending: Action[] = [];
  let frame = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let snapshot: { key: string; receipt: symbol } | null = null;
  let acceptedReceipt: symbol | undefined;
  let serverTurnActive = false;
  const cancel = () => {
    cancelAnimationFrame(frame);
    clearTimeout(timer);
    pending = [];
  };
  const flush = () => {
    const actions = pending;
    if (actions.length === 0) return;
    cancel();
    apply({ kind: "batch", actions });
  };
  const dispatch = (action: Action) => {
    snapshot = null;
    // An earlier immediate update could end the turn before React commits it.
    serverTurnActive = false;
    flush();
    apply(action);
  };
  return {
    drop: () => {
      cancel();
      snapshot = null;
      serverTurnActive = false;
    },
    observeCommit: (state) => {
      serverTurnActive = state.serverTurnActive;
      acceptedReceipt = state[acceptedControlSnapshot];
    },
    flush,
    dispatch,
    receive: (action: Action) => {
      if (action.kind === "reduced_state") {
        const key = controlKey(action);
        if (!snapshot || snapshot.receipt !== acceptedReceipt || snapshot.key !== key || pending.length === 0) {
          // Replay may already be queued ahead of this snapshot. Only the reducer can acknowledge it.
          const receipt = Symbol();
          dispatch({ ...action, receipt });
          snapshot = { key, receipt };
          return;
        }
        if (!action.state.turn_active) serverTurnActive = false;
      } else if (!isTextOnly(action, serverTurnActive)) {
        dispatch(action);
        return;
      }
      if (pending.push(action) > 1) return;
      timer = setTimeout(flush, FLUSH_FALLBACK_MS);
      frame = requestAnimationFrame(flush);
    },
  };
}
