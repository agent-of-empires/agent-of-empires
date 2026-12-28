import { useEffect, useReducer, useRef } from "react";
import { shownModals, useFocusTrap } from "../hooks/useFocusTrap";
import { IS_MAC, SHORTCUTS, SHORTCUTS_BY_ID, formatHelpShortcut } from "../lib/shortcuts";
import { CAPTION } from "../lib/surfaces";
import { CloseButton, Dialog } from "./Dialog";
import { HelpSymbols } from "./HelpSymbols";

interface Props {
  onClose: () => void;
  /** Element to restore focus to on close, captured before this view was lazy-loaded. */
  opener?: HTMLElement | null;
}

const TERMINAL_SHORTCUTS = [
  { key: "All keys", desc: "Relayed directly to the agent via PTY" },
  { key: "Ctrl+C", desc: "Send interrupt to agent" },
  { key: "Ctrl+D", desc: "Send EOF to agent" },
  { key: "Up/Down", desc: "Scroll terminal history" },
];

const SESSION_LIST_SHORTCUTS = [
  { key: "↑/↓ or j/k", desc: "Move through the focused session list" },
  { key: "Enter", desc: "Open the focused session" },
];

const MOBILE_GESTURES = [
  { key: "One finger", desc: "Swipe up/down to scroll the terminal" },
  { key: "Two fingers", desc: "Pinch to change the font size" },
  { key: "Tap pane", desc: "Open the soft keyboard" },
  { key: "Long-press ↑↓", desc: "Drag horizontally to emit ← →" },
  { key: "Hold session", desc: "Long-press a session to rename it" },
];

export function HelpOverlay({ onClose, opener }: Props) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const wasTop = useRef(false);
  const takenFrom = useRef<Element | null>(null);
  const [, renderAgain] = useReducer((n: number) => n + 1, 0);
  // A dialog over Help can close without App rendering, so watch the page for a change of the top dialog.
  useEffect(() => {
    const observer = new MutationObserver(() => {
      if ((shownModals().at(-1) === dialogRef.current) !== wasTop.current) renderAgain();
    });
    observer.observe(document.body, { childList: true, subtree: true, attributeFilter: ["hidden", "inert"] });
    return () => observer.disconnect();
  }, []);
  // After every render: Help takes the focus once it is the top dialog.
  useEffect(() => {
    const dialog = dialogRef.current;
    const isTop = shownModals().at(-1) === dialog;
    if (isTop && !wasTop.current && !dialog?.contains(document.activeElement)) {
      takenFrom.current = document.activeElement;
      contentRef.current?.focus({ preventScroll: true });
    }
    wasTop.current = isTop;
  });
  // The dialog that was over Help is gone by then, so the focus goes where that dialog had left it.
  useEffect(
    () => () => {
      const from = takenFrom.current;
      if (document.activeElement === document.body && from instanceof HTMLElement) from.focus();
    },
    [],
  );
  useFocusTrap(() => dialogRef.current, { restoreFocus: true, opener });

  const shortcuts = SHORTCUTS.map((s) => ({
    key: formatHelpShortcut(s.chord, IS_MAC),
    desc: s.description,
  }));

  return (
    <Dialog
      id="help-overlay"
      rootRef={dialogRef}
      title={<span className="text-text-bright">Help</span>}
      describedBy={false}
      panelClassName="md:w-[860px] md:max-h-[90vh]"
      onDismiss={onClose}
      headerEnd={<CloseButton onClick={onClose} />}
      footer={
        <p className="mr-auto text-[13px] md:text-sm text-text-secondary">
          Single-key shortcuts are disabled when typing in inputs.{" "}
          {formatHelpShortcut(SHORTCUTS_BY_ID.palette.chord, IS_MAC)} works everywhere.
        </p>
      }
    >
      {/* Focusable, so the arrow keys scroll it. */}
      <div
        ref={contentRef}
        tabIndex={0}
        role="group"
        aria-labelledby="help-overlay-title"
        className="-mx-2 grid grid-cols-1 gap-x-8 gap-y-5 rounded-md px-2 outline-none focus-visible:ring-2 focus-visible:ring-brand-500 md:grid-cols-2"
      >
        {/* First on a phone, where the keys below are of little use. */}
        <section className="min-w-0 md:order-last" data-testid="help-symbols">
          <h3 className={CAPTION}>Symbols</h3>
          <HelpSymbols />
        </section>
        <div className="min-w-0 space-y-5">
          <ShortcutGroup title="Dashboard" rows={shortcuts} keyClassName="text-brand-500 min-w-[32px]" />
          <ShortcutGroup
            title="Session list"
            rows={SESSION_LIST_SHORTCUTS}
            keyClassName="text-brand-500 min-w-[32px]"
          />
          <ShortcutGroup title="Terminal" rows={TERMINAL_SHORTCUTS} keyClassName="text-accent-600 min-w-[32px]" />
          <ShortcutGroup title="Mobile gestures" rows={MOBILE_GESTURES} keyClassName="text-accent-600" />
        </div>
      </div>
    </Dialog>
  );
}

function ShortcutGroup({
  title,
  rows,
  keyClassName,
}: {
  title: string;
  rows: { key: string; desc: string }[];
  keyClassName: string;
}) {
  return (
    <section>
      <h3 className={CAPTION}>{title}</h3>
      <div className="space-y-1.5">
        {rows.map((s) => (
          <div key={s.key} className="flex items-center gap-3">
            <kbd
              className={`font-mono text-[13px] md:text-xs bg-surface-900 border border-surface-700 rounded-md px-1.5 shrink-0 py-0.5 text-center ${keyClassName}`}
            >
              {s.key}
            </kbd>
            <span className="text-[15px] md:text-sm text-text-secondary">{s.desc}</span>
          </div>
        ))}
      </div>
    </section>
  );
}
