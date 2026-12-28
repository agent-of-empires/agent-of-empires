import { sendButtonClass } from "./messageFieldClasses";

/** Remains clickable while disconnected so `sendPrompt` can queue the message. */
export function SendButton({
  connected = true,
  disabled = false,
  waitingFor = null,
  connecting = false,
  title: titleOverride = null,
  label = null,
  onSend,
}: {
  connected?: boolean;
  disabled?: boolean;
  /** Replaces the state's own tooltip, so it says what the composer's reason line says. */
  title?: string | null;
  /** Replaces the state's own accessible name, likewise. */
  label?: string | null;
  /** For a Session that has never started: the Agent it waits for. */
  waitingFor?: string | null;
  /** The Worker is running; only the connection is down. */
  connecting?: boolean;
  onSend: () => void;
}) {
  const disconnectedLabel = waitingFor
    ? `Pending until ${waitingFor} is ready`
    : connecting
      ? "Send while disconnected"
      : "Queue message until session resumes";
  const title =
    titleOverride ??
    (disabled
      ? "Type a message to send"
      : connected
        ? "Send, Enter"
        : waitingFor || connecting
          ? disconnectedLabel
          : "Session not active, will send on resume");
  return (
    <button
      type="button"
      aria-label={label ?? (connected ? "Send message" : disconnectedLabel)}
      title={title}
      onClick={onSend}
      disabled={disabled}
      className={sendButtonClass(disabled)}
    >
      <PaperPlaneIcon />
    </button>
  );
}

export function PaperPlaneIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      width="14"
      height="14"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M22 2 11 13" />
      <path d="M22 2 15 22l-4-9-9-4 20-7Z" />
    </svg>
  );
}
