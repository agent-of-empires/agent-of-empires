import { createContext } from "react";

/** False in a kept transcript while another Session, or a pane, covers it. */
export const TranscriptActiveContext = createContext(true);
