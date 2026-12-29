import type { ReactNode } from "react";
import type { SessionStatus } from "../../lib/types";

export type CommandActionGroup = "Actions" | "Sessions" | "Conversations" | "Pages" | "Settings";

export interface CommandAction {
  id: string;
  title: string;
  subtitle?: string;
  /** A line of its own under the title, such as the text that matched. */
  detail?: string;
  /** Short facts at the end of the detail line; a phone gives them a line of their own. */
  meta?: string;
  /** What state the row's target is in, at the row's end. */
  state?: { text: string; className?: string; at?: string | null };
  group: CommandActionGroup;
  keywords?: string[];
  shortcut?: string;
  icon?: ReactNode;
  status?: SessionStatus;
  statusCreatedAt?: string | null;
  idleEnteredAt?: string | null;
  dormant?: boolean;
  perform: () => void;
}
