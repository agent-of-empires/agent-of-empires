import { useEffect } from "react";
import { isShortcutInput } from "../lib/editingFocus";
import { IS_MAC, matchShortcut } from "../lib/shortcuts";
import type { ShortcutActions } from "../lib/shortcuts";

export type { ShortcutActions };

interface PageKeyDetail {
  key: string;
  code: string;
  metaKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  repeat: boolean;
  typing: boolean;
}

/** `ready` is false while the actions can't act yet, for example before the server's read-only state is known. */
export function useKeyboardShortcuts(getActions: () => ShortcutActions, ready = true) {
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      const target = e.target instanceof Element ? e.target : null;
      // A field that marks itself closes its own open list on Escape, as does a popover marked "open"
      // (it exists only while open); the surface around it stays.
      if (e.key === "Escape" && target?.closest('[data-owns-escape][aria-expanded="true"], [data-owns-escape="open"]'))
        return;

      const isSessionInput = !!target?.closest(
        '[data-term="agent"], [data-term="paired"], [data-session-composer], [data-keyboard-proxy][data-session-input]',
      );
      const matched = matchShortcut(e, { mac: IS_MAC, isInput: isShortcutInput(target), isSessionInput });
      if (!matched) return;

      if (matched.preventDefault) e.preventDefault();
      if (matched.stopPropagation) e.stopPropagation();
      // A held key acts once: its repeats would flip a toggle, and the requests behind it, many times a second.
      if (e.repeat) return;
      getActions()[matched.shortcut.action]();
    };

    // A plugin page already preventDefaulted the real key. `typing` is the page's target, not this document's.
    const onPageKey = (event: Event) => {
      const detail = (event as CustomEvent<PageKeyDetail>).detail;
      if (!detail || typeof detail.key !== "string") return;
      const matched = matchShortcut(detail, { mac: IS_MAC, isInput: detail.typing === true, isSessionInput: false });
      if (!matched || detail.repeat === true) return;
      getActions()[matched.shortcut.action]();
    };

    // Capture phase: xterm.js stops propagation of Cmd/Ctrl combos.
    document.addEventListener("keydown", handler, true);
    window.addEventListener("aoe-page-key", onPageKey);
    // Lets browser tests wait until a shortcut can act, instead of racing the effect flush or the load.
    if (ready) document.documentElement.dataset.shortcutsReady = "true";
    return () => {
      document.removeEventListener("keydown", handler, true);
      window.removeEventListener("aoe-page-key", onPageKey);
    };
  }, [getActions, ready]);
}
