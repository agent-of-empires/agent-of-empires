import { createContext } from "react";

/** False in a transcript kept mounted while something else hides all of it. */
export const TranscriptShownContext = createContext(true);
