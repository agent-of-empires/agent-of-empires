import { createContext } from "react";

/** Removes a Not sent or Not confirmed message from the transcript; absent where there is nothing to dismiss. */
export const DismissLabelledPromptContext = createContext<
  ((id: string, attempt: number | undefined, browserLabel?: number | null) => void) | null
>(null);

/** Moves a Not sent message's text, and its files while still in memory, into an empty composer and drops the row.
 *  "busy" when the composer holds anything, which it then leaves as it is; `onFree` runs once it empties. */
export const PutBackLabelledPromptContext = createContext<
  | ((id: string, attempt: number | undefined, browserLabel?: number | null, onFree?: () => void) => "put" | "busy")
  | null
>(null);
