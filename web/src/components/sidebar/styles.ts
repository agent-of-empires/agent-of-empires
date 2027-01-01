export const TOOLBAR_BUTTON = "w-8 h-8 flex items-center justify-center cursor-pointer rounded-md transition-colors";
export const TOOLBAR_TINT = (on: boolean, onClass = "text-brand-500") =>
  on ? onClass : "text-text-dim hover:text-text-secondary";
export const DISABLED_ICON_BUTTON =
  "disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:text-text-muted disabled:hover:bg-transparent";
/** A row of the sidebar's actions or plugin pages; the open page's fill replaces the idle colours. */
export const NAV_ROW =
  "w-full shrink-0 flex items-center gap-2.5 h-8 px-2 rounded-md text-[13px] md:text-body cursor-pointer transition-colors duration-75 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:bg-transparent";
export const NAV_ROW_IDLE = "text-text-secondary hover:bg-surface-800 hover:text-text-primary";
/** A filled count pill at the end of a sidebar row; the caller adds its fill. */
const COUNT_PILL_BASE =
  "shrink-0 min-w-[1.25rem] rounded-full text-[11px] md:text-meta font-semibold leading-[1.25rem] tabular-nums text-center";
export const COUNT_PILL = `${COUNT_PILL_BASE} px-1.5`;
/** Fixed rail padding leaves room for scaled count text. */
export const COMPACT_COUNT_PILL = `${COUNT_PILL_BASE} px-[6px]`;
