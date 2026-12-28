type Placement = "before" | "after";
type Prefill = { text: string; placement: Placement };

const pending = new Map<string, Prefill[]>();
const listeners = new Set<() => void>();

/** Join the draft only after an explicit user action; never submit or replace it. */
export function requestComposerPrefill(sessionId: string, text: string, placement: Placement): void {
  pending.set(sessionId, [...(pending.get(sessionId) ?? []), { text, placement }]);
  listeners.forEach((listener) => listener());
}

export function consumeComposerPrefill(sessionId: string, draft: string): string | null {
  const texts = pending.get(sessionId);
  pending.delete(sessionId);
  if (!texts) return null;
  const before = texts.filter((entry) => entry.placement === "before").map((entry) => entry.text);
  const after = texts.filter((entry) => entry.placement === "after").map((entry) => entry.text);
  return [...before, draft, ...after].filter(Boolean).join("\n\n");
}

export function subscribeComposerPrefill(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
