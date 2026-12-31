import { useEffect, useEffectEvent, type RefObject } from "react";
import { menuBus } from "../lib/menuBus";

/**
 * While `active`, a mousedown outside every ref or an Escape keydown calls `onDismiss`. The Escape is
 * marked handled (`defaultPrevented`), so window-level Escape handlers, such as clearing the sidebar
 * selection, leave it to this popup. `onDismiss` gets the event, so a caller can restore focus after Escape only.
 * A context menu that opens dismisses the popup too: opened from the keyboard it has no mousedown, and Escape would
 * go to the popup behind it. `hasContextMenu` is for a popup whose own rows open one.
 */
export function useOutsideDismiss(
  active: boolean,
  refs: RefObject<HTMLElement | null>[],
  onDismiss: (e: Event) => void,
  hasContextMenu = false,
) {
  // The newest `onDismiss`, also before this render's effects have run.
  const dismiss = useEffectEvent(onDismiss);
  useEffect(() => {
    if (!active) return;
    const onMouseDown = (e: MouseEvent) => {
      if (refs.some((r) => r.current?.contains(e.target as Node))) return;
      dismiss(e);
    };
    const dismissForMenu = (e: Event) => dismiss(e);
    const onKeydown = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      dismiss(e);
    };
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeydown);
    if (!hasContextMenu) menuBus.addEventListener("close", dismissForMenu);
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeydown);
      menuBus.removeEventListener("close", dismissForMenu);
    };
    // Refs are stable containers.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active, hasContextMenu]);
}
