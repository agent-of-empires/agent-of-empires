import { useLayoutEffect, type RefObject } from "react";

const GAP_PX = 8;

/** Ends a menu that opens down inside the session list where the list ends, above the footer and a phone's keyboard,
 *  so it scrolls to its last entry. */
export function useFitInList(ref: RefObject<HTMLElement | null>, open: boolean) {
  useLayoutEffect(() => {
    const menu = ref.current;
    let list = menu?.parentElement;
    while (list && getComputedStyle(list).overflowY !== "auto") list = list.parentElement;
    if (!open || !menu || !list) return;
    const viewport = window.visualViewport;
    const fit = () => {
      const visible = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      const end = Math.min(list.getBoundingClientRect().bottom, visible);
      menu.style.maxHeight = `${Math.max(0, end - menu.getBoundingClientRect().top - GAP_PX)}px`;
    };
    // With nothing to scroll in the menu, iOS would scroll the list behind it.
    const holdList = (e: TouchEvent) => {
      if (e.cancelable && e.touches.length === 1 && menu.scrollHeight <= menu.clientHeight) e.preventDefault();
    };
    fit();
    const sizes = new ResizeObserver(fit);
    sizes.observe(menu);
    sizes.observe(list);
    menu.addEventListener("touchmove", holdList, { passive: false });
    list.addEventListener("scroll", fit);
    viewport?.addEventListener("resize", fit);
    viewport?.addEventListener("scroll", fit);
    return () => {
      sizes.disconnect();
      menu.removeEventListener("touchmove", holdList);
      list.removeEventListener("scroll", fit);
      viewport?.removeEventListener("resize", fit);
      viewport?.removeEventListener("scroll", fit);
    };
  }, [ref, open]);
}
