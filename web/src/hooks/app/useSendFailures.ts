import { useEffect } from "react";
import { addError, dismissError } from "../../lib/errorLog";
import { onSendFailure } from "../../lib/sendFailure";
import { requestOpenSession } from "../../lib/sessionRoute";
import type { SessionResponse } from "../../lib/types";

/** Puts a send that failed in a Session out of view in the error bar, with the way to it. */
export function useSendFailures(sessions: SessionResponse[], activeSessionId: string | null) {
  useEffect(
    () =>
      onSendFailure((id, refused) => {
        const title = sessions.find((s) => s.id === id)?.title;
        // The name comes early: a phone cuts the line after about 25 characters.
        const message = `Message to ${title ? `“${title}”` : "a session"} ${refused ? "failed" : "not confirmed"}`;
        // A file or the terminal covers the Session that is already open, so opening it would change nothing.
        const covered = id === activeSessionId;
        // The path also opens a Session that is not listed, such as one in Trash.
        const run = () => requestOpenSession(id, `/session/${encodeURIComponent(id)}`);
        const error = addError(message, covered ? undefined : { label: "Open session", run });
        return () => dismissError(error);
      }),
    [sessions, activeSessionId],
  );
}
