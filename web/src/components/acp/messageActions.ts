import { createContext } from "react";

export type MessageAction = "copy" | "copyMarkdown" | "edit" | "resend" | "putBack" | "select";

export const MESSAGE_ACTION_LABELS: Record<MessageAction, string> = {
  copy: "Copy",
  copyMarkdown: "Copy as Markdown",
  edit: "Edit and send again",
  resend: "Send again",
  putBack: "Put back",
  select: "Select text",
};

/** A message as its menu sees it. `canSend` is false where nothing may send, such as a read-only Session. */
export type MenuMessage =
  | { role: "assistant" }
  | { role: "user"; card: boolean; label: "notSent" | "unconfirmed" | null; canSend: boolean };

/** The menu's rows. A card or a prompt whose outcome isn't known offers no send: it could send twice. */
export function messageActionRows(m: MenuMessage): MessageAction[] {
  if (m.role === "assistant") return ["copy", "copyMarkdown", "select"];
  if (m.card || !m.canSend || m.label === "unconfirmed") return ["copy", "select"];
  return m.label === "notSent" ? ["copy", "putBack", "select"] : ["copy", "edit", "resend", "select"];
}

/** Loads a sent prompt into the composer, or sends it again; absent where nothing may send. */
export const PromptActionsContext = createContext<{
  edit: (id: string, onFree: () => void) => "put" | "busy";
  resend: (id: string) => void;
} | null>(null);
