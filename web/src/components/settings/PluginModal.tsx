import { useLayoutEffect, type ReactNode, type Ref } from "react";
import { CAPTION } from "../../lib/surfaces";
import type { PluginUpdateUiView } from "../../lib/api";
import { CancelButton, CloseButton, ConfirmButton, ModalFrame } from "../Dialog";
import { DIALOG_BODY, DIALOG_FOOTER } from "../../lib/surfaces";
import { uniqueSlots } from "./uniqueSlots";

interface Props {
  testId: string;
  ariaLabel: string;
  header: ReactNode;
  closeTestId: string;
  /** The Close button's accessible name. */
  closeLabel?: string;
  onClose: () => void;
  /** While busy, Escape, the backdrop and Close do nothing. */
  busy?: boolean;
  /** Set false when the caller owns Escape. */
  closeOnEscape?: boolean;
  rootRef?: Ref<HTMLDivElement>;
  /** Desktop size, as `md:` classes. */
  panelClassName?: string;
  /** Rendered outside the panel, e.g. a lightbox. */
  overlay?: ReactNode;
  /** The footer's buttons. */
  actions?: ReactNode;
  children: ReactNode;
}

/** Backdrop, panel, header-with-Close and footer shared by the plugin modals. */
export function PluginModal({
  testId,
  ariaLabel,
  header,
  closeTestId,
  closeLabel,
  onClose,
  busy = false,
  closeOnEscape = true,
  rootRef,
  panelClassName = "md:w-[32rem] md:max-h-[80vh]",
  overlay,
  actions,
  children,
}: Props) {
  const closeIfIdle = () => {
    if (!busy) onClose();
  };

  useLayoutEffect(() => {
    if (!closeOnEscape) return;
    const onKey = (e: KeyboardEvent) => {
      if (!busy && e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [busy, onClose, closeOnEscape]);

  return (
    <ModalFrame
      rootProps={{ ref: rootRef, role: "dialog", "aria-modal": true, "aria-label": ariaLabel, "data-testid": testId }}
      panelClassName={panelClassName}
      onBackdrop={busy ? undefined : onClose}
      outside={overlay}
    >
      <div className="flex items-start gap-3 px-5 max-md:px-4 pt-4 pb-1 max-md:pt-2 text-[15px] md:text-sm">
        <div className="flex-1 min-w-0">{header}</div>
        <CloseButton testId={closeTestId} label={closeLabel} disabled={busy} onClick={closeIfIdle} />
      </div>
      <div className={`${DIALOG_BODY} text-[15px] md:text-sm`}>{children}</div>
      {actions && <div className={DIALOG_FOOTER}>{actions}</div>}
    </ModalFrame>
  );
}

/** A labelled disclosure block: uppercase caption over its content. */
export function ModalSection({
  label,
  warn = false,
  testId,
  children,
}: {
  label: string;
  warn?: boolean;
  testId?: string;
  children: ReactNode;
}) {
  const color = warn ? "text-status-warning-text" : "text-text-secondary";
  return (
    <div className="mb-3" data-testid={testId}>
      <p className={`${CAPTION} !px-0 !mb-1 ${warn ? "!text-status-warning-text" : ""}`}>{label}</p>
      {typeof children === "string" ? <p className={`text-meta ${color}`}>{children}</p> : children}
    </div>
  );
}

/** Capabilities to approve. A name that does not say what it allows gets a line, worded as `capability_note` in Rust. */
export function CapabilityList({
  label,
  capabilities,
  testId,
}: {
  label: string;
  capabilities: string[];
  testId: string;
}) {
  if (capabilities.length === 0) return null;
  return (
    <ModalSection label={label} warn testId={testId}>
      <p className="text-meta text-status-warning-text">{capabilities.join(", ")}</p>
      {capabilities.includes("speech.input") && (
        <p className="mt-1 text-meta text-text-secondary">
          speech.input: while one of its pages is open, it can start your microphone without a press. The sound goes to
          your Speech server; the plugin gets the text.
        </p>
      )}
      {capabilities.includes("search.provide") && (
        <p className="mt-1 text-meta text-text-secondary">
          search.provide: it gets everything you type in the search (Ctrl+K), also when you look for a Session or a
          command, and its results show there.
        </p>
      )}
    </ModalSection>
  );
}

export function BuildSteps({ steps, testId }: { steps: string[]; testId: string }) {
  return <Commands label="Build commands (run as you, unsandboxed)" commands={steps} testId={testId} />;
}

/** The slots a plugin fills, and the commands its pages run in the terminal. */
export function PluginUiDisclosure({ ui }: { ui: PluginUpdateUiView[] }) {
  return (
    <>
      {ui.length > 0 && <ModalSection label="Dashboard UI slots">{uniqueSlots(ui)}</ModalSection>}
      <Commands
        label="Terminal views (run as you, unsandboxed, when opened)"
        commands={ui.flatMap((u) => u.terminal ?? [])}
        testId="plugin-terminal-views"
      />
    </>
  );
}

function Commands({ label, commands, testId }: { label: string; commands: string[]; testId: string }) {
  if (commands.length === 0) return null;
  return (
    <ModalSection label={label} warn testId={testId}>
      <ul className="space-y-0.5">
        {commands.map((command, i) => (
          <li
            key={i}
            className="font-mono text-[11px] md:text-meta text-text-secondary whitespace-pre-wrap break-words"
          >
            $ {command}
          </li>
        ))}
      </ul>
    </ModalSection>
  );
}

/** The footer's cancel/confirm pair; both disable while `busy`. */
export function ModalActions(p: {
  busy: boolean;
  cancelLabel: string;
  cancelTestId: string;
  onCancel: () => void;
  confirmLabel: string;
  confirmTestId: string;
  onConfirm: () => void;
}) {
  return (
    <>
      <CancelButton label={p.cancelLabel} testId={p.cancelTestId} disabled={p.busy} onClick={p.onCancel} />
      <ConfirmButton testId={p.confirmTestId} disabled={p.busy} onClick={p.onConfirm}>
        {p.confirmLabel}
      </ConfirmButton>
    </>
  );
}
