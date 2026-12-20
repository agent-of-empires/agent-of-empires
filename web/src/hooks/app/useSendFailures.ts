import { useEffect } from "react";
import { onSendFailure } from "../../lib/sendFailure";
import { requestOpenSession } from "../../lib/sessionRoute";
import { toastBus } from "../../lib/toastBus";
import type { SessionResponse } from "../../lib/types";

/** Puts a send that failed in a Session the user has left in the error bar, with the way to it. */
export function useSendFailures(sessions: SessionResponse[]) {
  useEffect(
    () =>
      onSendFailure((id) => {
        const title = sessions.find((s) => s.id === id)?.title;
        // The name comes early: a phone cuts the line after about 25 characters.
        const message = title ? `Message to “${title}” failed` : "Could not send your message";
        toastBus.handler?.action(message, "Open session", () => requestOpenSession(id));
      }),
    [sessions],
  );
}
