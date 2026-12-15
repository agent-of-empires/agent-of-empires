import { useEffect } from "react";
import { IS_MAC, matchShortcut } from "../lib/shortcuts";
import type { ShortcutActions } from "../lib/shortcuts";

export type { ShortcutActions };

/** `ready` is false while the actions can't act yet, for example before the server's read-only state is known. */
export function useKeyboardShortcuts(getActions: () => ShortcutActions, ready = true) {
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      const target = e.target instanceof Element ? e.target : null;
      const isInput =
        target instanceof HTMLElement &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          // A select's type-ahead jumps to options by letter, so bare keys there are typing.
          target.tagName === "SELECT" ||
          target.isContentEditable ||
          // A form whose first focus is a button, so a stray letter can't act behind it.
          !!target.closest("[data-no-bare-shortcuts]"));

      // A field that marks itself closes its own open list on Escape, as does a popover marked "open"
      // (it exists only while open); the surface around it stays.
      if (e.key === "Escape" && target?.closest('[data-owns-escape][aria-expanded="true"], [data-owns-escape="open"]'))
        return;

      const isSessionInput = !!target?.closest(
        '[data-term="agent"], [data-term="paired"], [data-session-composer], [data-keyboard-proxy][data-session-input]',
      );
      const matched = matchShortcut(e, { mac: IS_MAC, isInput, isSessionInput });
      if (!matched) return;

      if (matched.preventDefault) e.preventDefault();
      if (matched.stopPropagation) e.stopPropagation();
      getActions()[matched.shortcut.action]();
    };

    // Capture phase: xterm.js stops propagation of Cmd/Ctrl combos.
    document.addEventListener("keydown", handler, true);
    // Lets browser tests wait until a shortcut can act, instead of racing the effect flush or the load.
    if (ready) document.documentElement.dataset.shortcutsReady = "true";
    return () => document.removeEventListener("keydown", handler, true);
  }, [getActions, ready]);
}
