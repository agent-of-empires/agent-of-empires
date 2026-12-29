import type { ReactNode } from "react";
import type { SessionStatus } from "../../lib/types";

export type PluginGroupId = `plugin:${string}`;
export type CommandActionGroup = "Actions" | "Sessions" | "Conversations" | "Pages" | "Settings" | PluginGroupId;

/** What the plugin of one page found for the typed text. */
export interface PluginSearchGroup {
  id: PluginGroupId;
  title: string;
  /** How many the plugin has, which can be more than `actions`. */
  total: number;
  /** The first result is what was typed, so the group comes first. */
  direct: boolean;
  failed: boolean;
  /** The results are for an earlier text: shown so that the list keeps its place, but not to be chosen. */
  stale: boolean;
  actions: CommandAction[];
}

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
