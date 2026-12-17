import { useAuiState } from "@assistant-ui/react";

import { useLocalDay } from "../../hooks/useLocalDay";
import { useAcpPrefs } from "../../lib/acpPrefs";
import { messageTimeFull, messageTimeLabel } from "../../lib/messageTime";
import { Tooltip } from "../Tooltip";

/** When the current message was sent, with the full date and time on hover, while message times are on. */
export function MessageTime() {
  const { showMessageTimes } = useAcpPrefs();
  const createdAt = useAuiState((s) => s.message.createdAt);
  // Re-render when the day changes, so today's times gain their date.
  useLocalDay();
  if (!showMessageTimes || !(createdAt instanceof Date) || Number.isNaN(createdAt.getTime())) return null;
  return (
    <Tooltip text={messageTimeFull(createdAt)}>
      <time
        data-testid="message-time"
        dateTime={createdAt.toISOString()}
        tabIndex={0}
        className="text-[11px] md:text-meta tabular-nums text-text-dim"
      >
        {messageTimeLabel(createdAt, new Date())}
      </time>
    </Tooltip>
  );
}
