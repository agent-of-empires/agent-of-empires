import type { RuntimeHint, RuntimeState } from "./sandboxRuntimeStatus";

const DOT: Record<RuntimeState, string> = {
  running: "bg-status-running",
  stopped: "bg-status-warning",
  missing: "bg-text-dim",
  unknown: "bg-text-dim",
};

export function RuntimeStatusBadge({ state, label }: { state: RuntimeState; label: string }) {
  return (
    <span className="inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap text-[13px] text-text-secondary">
      <span aria-hidden className={`h-[7px] w-[7px] rounded-full ${DOT[state]}`} />
      {label}
    </span>
  );
}

export function RuntimeHintText({ hint }: { hint: RuntimeHint }) {
  if (!hint.command) return <>{hint.text}</>;
  return (
    <>
      {hint.text} <code className="font-mono">{hint.command}</code>.
    </>
  );
}
