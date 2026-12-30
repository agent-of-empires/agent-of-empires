import { useEffect, useRef, useState, type RefObject } from "react";

/** Adds a server, which first looks at its address. Its problem in words, or null when it is added or was left. */
export type Add = (left: AbortSignal) => Promise<string | null>;

/** Counts what was typed or scanned and would be lost with its screen. */
export function useEntered(entered: RefObject<number>, any: boolean) {
  useEffect(() => {
    if (!any) return;
    entered.current++;
    return () => {
      entered.current--;
    };
  }, [entered, any]);
}

/** For a screen with an Add button: one at a time, and leaving the screen drops it. */
export function useAdding() {
  const [adding, setAdding] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const running = useRef<AbortController | null>(null);
  useEffect(() => () => running.current?.abort(), []);
  const run = async (add: Add) => {
    if (running.current) return;
    const mine = (running.current = new AbortController());
    setAdding(true);
    setProblem(null);
    const said = await add(mine.signal);
    if (mine.signal.aborted) return;
    running.current = null;
    setAdding(false);
    setProblem(said);
  };
  return { adding, problem, run };
}
