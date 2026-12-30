// Streamed chunks wait for the next frame, so a backlog costs one reducer pass and one render.

import type { Dispatch } from "react";
import { isChunkRow } from "../../lib/acpTypes";
import type { Action } from "./reducer";

/** `requestAnimationFrame` does not run in a hidden page. */
export const FLUSH_FALLBACK_MS = 100;

export interface ActionBuffer {
  /** Applies what waits, then `action`, so the reducer sees every action in the order it was made. */
  dispatch: Dispatch<Action>;
  /** Takes a live socket action. A chunk waits, with the control snapshot behind it; anything else applies at once,
   *  so a turn or card change still renders on its own. */
  receive: Dispatch<Action>;
  flush: () => void;
  drop: () => void;
}

/** A streamed chunk's raw frame or transcript row. */
function isChunk(action: Action): boolean {
  if (action.kind === "transcript_append") return isChunkRow(action.row);
  if (action.kind !== "frame") return false;
  const { event } = action.frame;
  return typeof event === "object" && ("AgentMessageChunk" in event || "AgentThoughtChunk" in event);
}

export function createActionBuffer(apply: Dispatch<Action>): ActionBuffer {
  let pending: Action[] = [];
  let frame = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const drop = () => {
    cancelAnimationFrame(frame);
    clearTimeout(timer);
    pending = [];
  };
  const flush = () => {
    const actions = pending;
    if (actions.length === 0) return;
    drop();
    apply({ kind: "batch", actions });
  };
  const dispatch = (action: Action) => {
    flush();
    apply(action);
  };
  return {
    drop,
    flush,
    dispatch,
    receive: (action: Action) => {
      if (!isChunk(action) && (action.kind !== "reduced_state" || pending.length === 0)) {
        dispatch(action);
        return;
      }
      if (pending.push(action) > 1) return;
      timer = setTimeout(flush, FLUSH_FALLBACK_MS);
      frame = requestAnimationFrame(flush);
    },
  };
}
