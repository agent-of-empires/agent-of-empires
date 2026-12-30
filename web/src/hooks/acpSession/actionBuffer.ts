// Live socket actions wait for the next frame, so a backlog costs one reducer pass and one render.

import type { Dispatch } from "react";
import type { Action } from "./reducer";

/** `requestAnimationFrame` does not run in a hidden page. */
export const FLUSH_FALLBACK_MS = 100;

export interface ActionBuffer {
  /** Applies what waits, then `action`, so the reducer sees every action in the order it was made. */
  dispatch: Dispatch<Action>;
  /** Applies `action` with the rest of its frame. */
  enqueue: Dispatch<Action>;
  flush: () => void;
  drop: () => void;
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
  return {
    drop,
    flush,
    enqueue: (action: Action) => {
      if (pending.push(action) > 1) return;
      timer = setTimeout(flush, FLUSH_FALLBACK_MS);
      frame = requestAnimationFrame(flush);
    },
    dispatch: (action: Action) => {
      flush();
      apply(action);
    },
  };
}
