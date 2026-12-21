// Confirm-dialog copy for switching views.

import type { TerminalCheck, TerminalSwitchReason } from "./api";

export interface SwitchViewCopy {
  title: string;
  body: string;
  confirmLabel: string;
}

/** `keepsContext` comes from the server's `keeps_context`. */
export function switchViewCopy(keepsContext: boolean): SwitchViewCopy {
  const otherClients = " This changes the Session's runtime for every client, so other devices follow the new runtime.";
  return {
    title: "Switch to structured view",
    confirmLabel: "Switch to structured",
    body: keepsContext
      ? `Switch this session to the structured view? The terminal and its scrollback are cleared, but the conversation continues in structured view when it has a saved transcript, otherwise it starts fresh; the agent restarts.${otherClients}`
      : `Switch this session to the structured view? The terminal and its scrollback are destroyed; the agent restarts with a fresh conversation.${otherClients}`,
  };
}

export interface TerminalSwitchPlan extends SwitchViewCopy {
  confirmDisabled: boolean;
  /** The `conversation` the switch request carries; absent sends no body. */
  conversation?: "continue" | "fresh";
}

const TERMINAL_TITLE = "Switch to terminal";
const TERMINAL_CONFIRM = "Switch to terminal";
const OTHER_CLIENTS_RUNTIME =
  " This changes the Session's runtime for every client, so other devices follow the new runtime.";

const FRESH_WHY: Partial<Record<TerminalSwitchReason, string>> = {
  agent_not_resumable: "This agent can't carry a conversation into the terminal.",
  no_conversation_yet: "There is no conversation to carry over yet.",
  conversation_not_bound: "This session's conversation isn't linked to the agent's saved history.",
  sandboxed: "This session runs in a sandbox, which can't carry its conversation into the terminal.",
  resume_unverifiable:
    "This session's earlier conversation can't be verified in the agent's saved history, so it can't be resumed in the terminal.",
};

function blockedBody(check: TerminalCheck): string {
  switch (check.reason) {
    case "conversation_not_bound":
      return "This session's conversation isn't linked to the agent's saved history, so it can't be carried into the terminal. Bind it with `aoe session set-session-id` first.";
    case "sandboxed":
      return check.container === "stopped"
        ? "This session runs in a sandbox that is stopped, so its conversation can't be carried into the terminal yet."
        : "This session runs in a sandbox, so its conversation can't be carried into the terminal.";
    case "handoff_pending":
      return "A view switch is still finishing. Try again in a moment.";
    case "no_terminal_tool":
      return `${check.agent} has no terminal tool. Switch to another agent before switching to the terminal.`;
    case "context_unconfirmed":
      return "The conversation is still being saved. Try again in a moment.";
    case "command_selector_conflict":
      return "This session's command picks a conversation with its own session flag, and AoE holds one for it too. Remove the session flag from its command or arguments to switch.";
    case "session_changed":
      return "The session changed during the check. Close this dialog and try again.";
    case "not_structured":
      return "This session isn't in structured view.";
    default:
      return "This session can't switch to the terminal right now.";
  }
}

/** What the terminal-switch dialog shows and sends for a `terminal-check` result. */
export function terminalSwitchPlan(check: TerminalCheck): TerminalSwitchPlan {
  const base = { title: TERMINAL_TITLE, confirmLabel: TERMINAL_CONFIRM, confirmDisabled: false };
  switch (check.context) {
    case "continues":
      return {
        ...base,
        conversation: "continue",
        body:
          check.reason === "earlier_conversation"
            ? `The terminal returns to this session's earlier conversation, from before structured view.${OTHER_CLIENTS_RUNTIME}`
            : `The conversation continues in the terminal. The structured view is closed.${OTHER_CLIENTS_RUNTIME}`,
      };
    case "starts_fresh":
      return {
        ...base,
        conversation: "fresh",
        body: `${(check.reason && FRESH_WHY[check.reason]) ?? ""} A new conversation starts in the terminal. The structured view is closed.${OTHER_CLIENTS_RUNTIME}`.trim(),
      };
    case "blocked":
      return { ...base, confirmDisabled: true, body: blockedBody(check) };
    case "command_decides":
      return {
        ...base,
        body: `This session's own command picks which conversation the terminal opens. The structured view is closed.${OTHER_CLIENTS_RUNTIME}`,
      };
  }
}
