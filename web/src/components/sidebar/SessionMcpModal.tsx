import type { RefObject } from "react";
import type { SessionResponse } from "../../lib/types";
import { BUTTON_GHOST } from "../../lib/surfaces";
import { McpToggles } from "../McpToggles";
import { SidebarModal } from "./SidebarModal";

const AGENT_UP: ReadonlySet<SessionResponse["status"]> = new Set(["Running", "Waiting", "Idle", "Starting"]);

export function SessionMcpModal({
  session,
  onClose,
  returnFocusTo,
}: {
  session: SessionResponse;
  onClose: () => void;
  returnFocusTo?: RefObject<HTMLElement | null>;
}) {
  return (
    <SidebarModal
      testId="session-mcp-modal"
      label="MCP servers"
      heading="MCP servers"
      title={session.title}
      returnFocusTo={returnFocusTo}
      onCancel={onClose}
    >
      <div className="px-4 py-3">
        <McpToggles scope={{ layer: "session", session: session.id, running: AGENT_UP.has(session.status) }} />
      </div>
      <div className="px-4 py-3 border-t border-surface-700/40 flex justify-end">
        <button type="button" onClick={onClose} className={BUTTON_GHOST}>
          Close
        </button>
      </div>
    </SidebarModal>
  );
}
