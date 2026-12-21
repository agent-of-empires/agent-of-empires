import { createContext } from "react";

/** Removes a Not sent or Not confirmed message from the transcript; absent where there is nothing to dismiss. */
export const DismissLabelledPromptContext = createContext<
  ((id: string, attempt: number | undefined, browserLabel?: number | null) => void) | null
>(null);
