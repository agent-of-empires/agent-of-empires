import { useEffect } from "react";
import { addError, setErrorsSession } from "../../lib/errorLog";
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
        const run = () => {
          // The path also opens a Session that is not listed, such as one in Trash.
          requestOpenSession(id, `/session/${encodeURIComponent(id)}`);
          // An unsaved file keeps the user here and a terminal view never shows the failure, so the error goes only
          // once the transcript is in view.
          return false;
        };
        addError(message, { label: "Open session", run, sessionId: id });
      }),
    [sessions],
  );
  useEffect(() => setErrorsSession(activeSessionId), [activeSessionId]);
}
