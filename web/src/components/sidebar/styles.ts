export const TOOLBAR_BUTTON = "w-8 h-8 flex items-center justify-center cursor-pointer rounded-md transition-colors";
export const TOOLBAR_TINT = (on: boolean, onClass = "text-brand-500") =>
  on ? onClass : "text-text-dim hover:text-text-secondary";
export const DISABLED_ICON_BUTTON =
  "disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:text-text-muted disabled:hover:bg-transparent";
/** A filled count pill at the end of a sidebar row; the caller adds its fill. */
export const COUNT_PILL =
  "shrink-0 min-w-[1.25rem] rounded-full px-1.5 text-[11px] md:text-meta font-semibold leading-[1.25rem] tabular-nums text-center";
