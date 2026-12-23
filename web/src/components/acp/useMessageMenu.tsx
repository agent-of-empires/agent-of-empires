import { useRef, useState, type MouseEvent, type TouchEvent } from "react";

import { ContextMenu, MenuItem } from "../ContextMenu";
import { useLongPress } from "../sidebar/useLongPress";
import { useContextMenu } from "../useContextMenu";
import { MESSAGE_ACTION_LABELS, type MessageAction } from "./messageActions";

/** Selects the text of the message's `[data-message-body]` parts, or the whole message for a card, so the browser's
 *  own handles adjust it. */
export function selectMessageText(root: HTMLElement) {
  const bodies = root.querySelectorAll("[data-message-body]");
  const selection = window.getSelection();
  if (!selection) return;
  const range = document.createRange();
  range.setStartBefore(bodies[0] ?? root.firstChild ?? root);
  range.setEndAfter(bodies[bodies.length - 1] ?? root.lastChild ?? root);
  selection.removeAllRanges();
  selection.addRange(range);
}

/**
 * The menu a long press (touch) or right-click (desktop) opens on a message. Spread `rootProps` and `rootRef` on the
 * message's root and render `menu` inside it.
 */
export function useMessageMenu(
  rows: readonly MessageAction[],
  act: (action: MessageAction, root: HTMLElement) => void,
) {
  const rootRef = useRef<HTMLDivElement>(null);
  const openedAtRef = useRef(0);
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<{ x: number; y: number }>(openedAtRef);
  // While a finger is down the browser's own callout and text selection would open over the menu.
  const [pressing, setPressing] = useState(false);
  const longPress = useLongPress(rows.length > 0, (x, y) => {
    openedAtRef.current = Date.now();
    openMenu({ x, y });
  });
  // The menu is a portal: its events reach the root through React, not through the page.
  const inMessage = (e: { target: EventTarget }) => !!rootRef.current?.contains(e.target as Node);
  const onContextMenu = (e: MouseEvent) => {
    if (!inMessage(e)) return;
    // A selection or a link keeps the browser's menu, with its Copy and Copy link address.
    const selection = window.getSelection();
    if (selection && !selection.isCollapsed && rootRef.current?.contains(selection.anchorNode)) return;
    if ((e.target as Element).closest("a[href]") || rows.length === 0) return;
    e.preventDefault();
    openMenu({ x: e.clientX, y: e.clientY });
  };
  const end = (handler: (e: TouchEvent) => void) => (e: TouchEvent) => {
    setPressing(false);
    handler(e);
  };
  const rootProps = {
    onContextMenu,
    onTouchStart: (e: TouchEvent) => {
      if (!inMessage(e)) return;
      if (rows.length > 0) setPressing(true);
      longPress.handlers.onTouchStart(e);
    },
    onTouchMove: longPress.handlers.onTouchMove,
    onTouchEnd: end(longPress.handlers.onTouchEnd),
    onTouchCancel: end(longPress.handlers.onTouchCancel),
    "data-pressing": pressing || undefined,
  };
  const element = menu && (
    <ContextMenu
      menu={menu}
      menuRef={menuRef}
      testId="message-menu"
      sheetOnMobile
      role="menu"
      label="Message actions"
      onClose={closeMenu}
    >
      {rows.map((action) => (
        <MenuItem
          key={action}
          role="menuitem"
          testId={`message-menu-${action}`}
          onClick={() => {
            closeMenu();
            if (rootRef.current) act(action, rootRef.current);
          }}
        >
          {MESSAGE_ACTION_LABELS[action]}
        </MenuItem>
      ))}
    </ContextMenu>
  );
  return { rootRef, rootProps, menu: element };
}
