import { useLayoutEffect, type RefObject } from "react";

const GAP_PX = 8;
/** About five entries. */
export const SHORT_PX = 200;

/** Ends a menu that opens down inside the session list where the list ends, above the footer and a phone's keyboard,
 *  so it scrolls to its last entry. */
export function useFitInList(ref: RefObject<HTMLElement | null>, open: boolean) {
  useLayoutEffect(() => {
    const menu = ref.current;
    let list = menu?.parentElement;
    let titleRow = list;
    while (list && getComputedStyle(list).overflowY !== "auto") {
      titleRow = list;
      list = list.parentElement;
    }
    if (!open || !menu || !list || !titleRow) return;
    const viewport = window.visualViewport;
    const fit = () => {
      const visible = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      const end = Math.min(list.getBoundingClientRect().bottom, visible);
      menu.style.maxHeight = `${Math.max(0, end - menu.getBoundingClientRect().top - GAP_PX)}px`;
      // With nothing to scroll in the menu, iOS would scroll the list behind it.
      menu.style.touchAction = menu.scrollHeight > menu.clientHeight ? "" : "pinch-zoom";
    };
    fit();
    // Short of room, it first scrolls the rows above the title row away.
    if (menu.scrollHeight > menu.clientHeight && menu.clientHeight < SHORT_PX) {
      list.scrollTop += titleRow.getBoundingClientRect().top - list.getBoundingClientRect().top;
      fit();
    }
    const sizes = new ResizeObserver(fit);
    sizes.observe(menu);
    sizes.observe(list);
    list.addEventListener("scroll", fit);
    viewport?.addEventListener("resize", fit);
    viewport?.addEventListener("scroll", fit);
    return () => {
      sizes.disconnect();
      list.removeEventListener("scroll", fit);
      viewport?.removeEventListener("resize", fit);
      viewport?.removeEventListener("scroll", fit);
    };
  }, [ref, open]);
}
