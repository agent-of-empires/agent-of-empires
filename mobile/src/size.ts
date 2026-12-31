/** macOS shows an iPad app at about 77 percent. Enlarged by this, a page is as large as in Safari. */
const LIKE_SAFARI = 1 / 0.77;

/** What Cmd + and Cmd - step through. 1 is as large as in Safari. */
export const SIZES = [0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2] as const;

/** One of `SIZES`, whatever was stored. */
export const readStoredSize = (stored: string | null): number => SIZES.find((size) => String(size) === stored) ?? 1;

/** The next larger or smaller size, or with 0 the first one again. */
export function nextSize(size: number, by: SizeStep): number {
  if (by === 0) return 1;
  const at = SIZES.findIndex((one) => one === size);
  return SIZES[Math.min(SIZES.length - 1, Math.max(0, at + by))]!;
}

export type SizeStep = -1 | 0 | 1;

/** Whether a size is not the last one in that direction. */
export const canStep = (size: number, by: -1 | 1) => nextSize(size, by) !== size;

/**
 * Says whether a step counts. On a Mac one press of Cmd + can come from the menu bar and from the page, in any order, so
 * for a moment only the one that came first is heard. A held key comes from that one again and again.
 */
export function countOnce(now: () => number = Date.now) {
  let heard: SizeSource | null = null;
  let at = 0;
  return (from: SizeSource): boolean => {
    if (heard !== null && from !== heard && now() - at < 500) return false;
    heard = from;
    at = now();
    return true;
  };
}

export type SizeSource = "menu" | "page";

/** How much larger the app draws everything. */
export const scaleOf = (size: number) => size * LIKE_SAFARI;
