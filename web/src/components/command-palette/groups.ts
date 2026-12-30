import type { CommandActionGroup, PluginGroupId } from "./types";

export type BuiltInGroup = Exclude<CommandActionGroup, PluginGroupId>;

/** What plugins found goes between Sessions and Conversations. */
export const GROUPS_BEFORE_PLUGINS: BuiltInGroup[] = ["Actions", "Sessions"];
export const GROUPS_AFTER_PLUGINS: BuiltInGroup[] = ["Conversations", "Pages", "Settings"];

export type PaletteTab = "All" | CommandActionGroup;
