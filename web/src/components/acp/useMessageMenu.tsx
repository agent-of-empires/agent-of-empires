import { useRef, useState, type MouseEvent, type TouchEvent } from "react";

import { ContextMenu, MenuItem } from "../ContextMenu";
import { useLongPress } from "../sidebar/useLongPress";
import { useContextMenu } from "../useContextMenu";
import { MESSAGE_ACTION_LABELS, type MessageAction } from "./messageActions";

/** Where a press or right-click landed: the element under it and its height below the message's top, which a
 *  scroll doesn't change. */
export interface MessagePress {
  target: Element | null;
  y: number;
}

/** Selects the `[data-message-body]` part under the press, else the part nearest it, or the whole message for a card,
 *  so the browser's own handles adjust it. */
export function selectMessageText(root: HTMLElement, at: MessagePress | null) {
  const bodies = root.querySelectorAll("[data-message-body]");
  const selection = window.getSelection();
  if (!selection) return;
  const range = document.createRange();
  const under = at?.target?.closest("[data-message-body]");
  // One range can't skip the tool cards between text parts, so off a part it takes the one nearest the press.
  const part = under && root.contains(under) ? under : nearest(root, bodies, at);
  // A closed summary would hide the selection.
  const details = part?.closest("details");
  if (details) details.open = true;
  if (part) range.selectNodeContents(part);
  else range.selectNodeContents(root);
  selection.removeAllRanges();
  selection.addRange(range);
}

function nearest(root: HTMLElement, bodies: NodeListOf<Element>, at: MessagePress | null) {
  if (bodies.length < 2 || !at) return bodies[0];
  const y = at.y + root.getBoundingClientRect().top;
  const away = (el: Element) => {
    const { top, bottom } = el.getBoundingClientRect();
    return y < top ? top - y : y > bottom ? y - bottom : 0;
  };
  return [...bodies].reduce((best, el) => (away(el) < away(best) ? el : best));
}

/** The message's text parts as shown, without the controls marked `data-copy-skip`. A part not rendered, as in a
 *  closed summary, gives its text content. */
export function messageBodyText(root: HTMLElement) {
  return [...root.querySelectorAll<HTMLElement>("[data-message-body]")]
    .map((body) => {
      // A part not rendered gives its text content, which ignores `hidden`, so its controls come out of a copy.
      if (body.getClientRects().length === 0) {
        const copy = body.cloneNode(true) as HTMLElement;
        for (const el of copy.querySelectorAll("[data-copy-skip]")) el.remove();
        return copy.textContent ?? "";
      }
      const skipped = [...body.querySelectorAll<HTMLElement>("[data-copy-skip]")].filter((el) => !el.hidden);
      for (const el of skipped) el.hidden = true;
      const text = body.innerText || body.textContent || "";
      for (const el of skipped) el.hidden = false;
      return text;
    })
    .join("\n\n");
}

/**
 * The menu a long press (touch) or right-click (desktop) opens on a message. Spread `rootProps` and `rootRef` on the
 * message's root and render `menu` inside it. `keepImages` leaves an image's gestures to the browser, for images with
 * no other way to be saved.
 */
export function useMessageMenu(
  rows: readonly MessageAction[],
  act: (action: MessageAction, root: HTMLElement, at: MessagePress | null) => void,
  keepImages = false,
) {
  const rootRef = useRef<HTMLDivElement>(null);
  const openedAtRef = useRef(0);
  // What the press or right-click landed on, for Select text.
  const atRef = useRef<MessagePress | null>(null);
  // Focus goes back to the message's first control when the sheet closes.
  const [focusBack] = useState(() => ({
    get current() {
      return rootRef.current?.querySelector<HTMLElement>("button") ?? null;
    },
  }));
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<{ x: number; y: number }>(openedAtRef);
  const belowTop = (y: number) => y - (rootRef.current?.getBoundingClientRect().top ?? 0);
  // While a finger is down the browser's own callout and text selection would open over the menu.
  const [pressing, setPressing] = useState(false);
  const longPress = useLongPress(rows.length > 0, (x, y) => {
    openedAtRef.current = Date.now();
    atRef.current = { target: document.elementFromPoint(x, y), y: belowTop(y) };
    openMenu({ x, y });
  });
  // The menu is a portal: its events reach the root through React, not through the page.
  const inMessage = (e: { target: EventTarget }) => !!rootRef.current?.contains(e.target as Node);
  // A selection touching this message, wherever it started, a link, a kept image, tool output or Thinking keeps the
  // browser's own menu and selection.
  const browsers = (target: EventTarget) => {
    const selection = window.getSelection();
    const root = rootRef.current;
    if (root && selection && !selection.isCollapsed && selection.rangeCount > 0) {
      if (selection.getRangeAt(0).intersectsNode(root)) return true;
    }
    return !!(target as Element).closest(
      keepImages ? "a[href], img, [data-browser-menu]" : "a[href], [data-browser-menu]",
    );
  };
  const onContextMenu = (e: MouseEvent) => {
    if (!inMessage(e) || rows.length === 0 || browsers(e.target)) return;
    e.preventDefault();
    atRef.current = { target: e.target as Element, y: belowTop(e.clientY) };
    openMenu({ x: e.clientX, y: e.clientY });
  };
  const end = (handler: (e: TouchEvent) => void) => (e: TouchEvent) => {
    setPressing(false);
    handler(e);
  };
  const rootProps = {
    onContextMenu,
    onTouchStart: (e: TouchEvent) => {
      if (!inMessage(e) || browsers(e.target)) return;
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
      returnFocusTo={focusBack}
    >
      {rows.map((action) => (
        <MenuItem
          key={action}
          role="menuitem"
          testId={`message-menu-${action}`}
          onClick={() => {
            closeMenu();
            if (rootRef.current) act(action, rootRef.current, atRef.current);
          }}
        >
          {MESSAGE_ACTION_LABELS[action]}
        </MenuItem>
      ))}
    </ContextMenu>
  );
  return { rootRef, rootProps, menu: element };
}
