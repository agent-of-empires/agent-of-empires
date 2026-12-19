import { useAuiState } from "@assistant-ui/react";

import { useLocalDay } from "../../hooks/useLocalDay";
import { useAcpPrefs } from "../../lib/acpPrefs";
import { messageTimeFull, messageTimeLabel } from "../../lib/messageTime";
import { Tooltip } from "../Tooltip";

/** When the current message was sent, with the full date and time on hover, while message times are on. */
export function MessageTime() {
  const { showMessageTimes } = useAcpPrefs();
  const createdAt = useAuiState((s) => s.message.createdAt);
  // The placeholder reply shown until the agent's first row is rebuilt with the current time.
  const placeholder = useAuiState((s) => s.message.metadata.isOptimistic === true);
  // Re-render when the day or zone changes, so today's times gain their date. Passing the zone
  // keeps cached formatters from holding on to an old one.
  const { zone } = useLocalDay();
  if (!showMessageTimes || placeholder || !(createdAt instanceof Date) || Number.isNaN(createdAt.getTime()))
    return null;
  return (
    <Tooltip text={messageTimeFull(createdAt, undefined, zone)} multiline>
      <time
        data-testid="message-time"
        dateTime={createdAt.toISOString()}
        tabIndex={0}
        className="text-[11px] md:text-meta tabular-nums text-text-dim"
      >
        {messageTimeLabel(createdAt, new Date(), undefined, zone)}
      </time>
    </Tooltip>
  );
}
