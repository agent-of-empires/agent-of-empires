import { useEffect } from "react";

import { setPageSurface, type PageSurface } from "../lib/theme";

/**
 * The strip under a phone's clock, which an app added with a translucent bar draws beneath: the page colour, never content. Fixed and
 * opaque, so iOS 26 tints the status bar from it rather than blurring; under sheets and dialogs, and following the
 * visible viewport while the keyboard pans the page. A browser's own bar takes the same colour from `theme-color`.
 */
export function ClockStrip({ surface }: { surface: PageSurface }) {
  useEffect(() => {
    setPageSurface(surface);
    return () => setPageSurface("900");
  }, [surface]);
  return (
    <div
      className={`md:hidden fixed inset-x-0 top-[var(--vv-offset-top,0px)] z-30 h-[env(safe-area-inset-top)] transition-colors duration-[400ms] [mask-image:linear-gradient(to_bottom,#000_calc(100%-0.375rem),transparent)] ${
        surface === "950" ? "bg-surface-950" : "bg-surface-900"
      }`}
    />
  );
}
