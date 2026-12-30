import { useEffect, useLayoutEffect, useRef, type ReactNode, type RefObject } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { ModalFrame } from "../Dialog";

/** Portal-free modal shell for the sidebar row pickers. Escape and backdrop clicks cancel unless `locked`. */
export function SidebarModal({
  testId,
  label,
  heading,
  title,
  subtitle,
  locked = false,
  layer = "z-[60]",
  returnFocusTo,
  onCancel,
  children,
}: {
  testId: string;
  label: string;
  heading: string;
  title: string;
  subtitle?: ReactNode;
  locked?: boolean;
  layer?: string;
  /** Takes focus on close when the control that opened the modal is gone, like a removed menu item. */
  returnFocusTo?: RefObject<HTMLElement | null>;
  onCancel: () => void;
  children: ReactNode;
}) {
  // A layout effect so the listener sees the latest `locked` before a document keydown
  // can run; nothing flushes passive effects ahead of a native listener.
  useLayoutEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !locked) onCancel();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onCancel, locked]);

  const panelRef = useRef<HTMLDivElement>(null);
  useFocusTrap(() => panelRef.current, { restoreFocus: true });
  useEffect(() => {
    const panel = panelRef.current;
    if (panel && !panel.contains(document.activeElement)) panel.focus();
  }, []);
  useEffect(
    () => () => {
      const active = document.activeElement;
      if (!active || active === document.body) returnFocusTo?.current?.focus({ preventScroll: true });
    },
    [returnFocusTo],
  );

  return (
    <ModalFrame
      layer={layer}
      rootProps={{ "data-testid": `${testId}-backdrop`, role: "dialog", "aria-modal": true, "aria-label": label }}
      panelProps={{ "data-testid": testId, ref: panelRef, tabIndex: -1 }}
      panelClassName="md:max-w-sm md:max-h-[90vh]"
      onBackdrop={locked ? undefined : onCancel}
    >
      <div className="px-4 pt-3 pb-2 max-md:pt-1">
        <div className="text-[15px] md:text-sm font-mono text-text-primary truncate" title={title}>
          {heading}
          <span className="text-text-muted"> · {title}</span>
        </div>
        {subtitle}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto">{children}</div>
    </ModalFrame>
  );
}
