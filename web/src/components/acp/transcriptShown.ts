import { createContext } from "react";

/** False in a transcript kept mounted while another Session, or another phone view, hides it. */
export const TranscriptShownContext = createContext(true);
