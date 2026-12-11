// State a card keeps while its request waits: a draft answer, a decision in flight, a link already opened. Kept per
// request rather than per card, so the transcript's card and the phone's sheet show the same request the same way, and
// one can't send while the other is sending. It goes once no card shows the request.

import { useCallback, useSyncExternalStore } from "react";

export type RequestPhase = "pending" | "submitting" | "rolled-back";

const states = new Map<string, Map<string, unknown>>();
const listeners = new Map<string, Set<() => void>>();

function read<T>(nonce: string, field: string, initial: () => T): T {
  let fields = states.get(nonce);
  if (!fields) states.set(nonce, (fields = new Map()));
  if (!fields.has(field)) fields.set(field, initial());
  return fields.get(field) as T;
}

/** Like `useState`, shared by every card showing the request `nonce`. */
export function useRequestState<T>(
  nonce: string,
  field: string,
  initial: () => T,
): [T, (next: T | ((prev: T) => T)) => void] {
  const subscribe = useCallback(
    (cb: () => void) => {
      let set = listeners.get(nonce);
      if (!set) listeners.set(nonce, (set = new Set()));
      set.add(cb);
      return () => {
        set.delete(cb);
        // Deferred, so a card handing the request to another (or remounting) keeps it.
        queueMicrotask(() => {
          if (listeners.get(nonce)?.size) return;
          listeners.delete(nonce);
          states.delete(nonce);
        });
      };
    },
    [nonce],
  );
  const value = useSyncExternalStore(subscribe, () => read(nonce, field, initial));
  // A late update, such as a decision settling after its request left every card, has nothing left to change.
  const set = useCallback(
    (next: T | ((prev: T) => T)) => {
      const fields = states.get(nonce);
      if (!fields?.has(field)) return;
      fields.set(field, typeof next === "function" ? (next as (prev: T) => T)(fields.get(field) as T) : next);
      for (const cb of listeners.get(nonce) ?? []) cb();
    },
    [nonce, field],
  );
  return [value, set];
}
