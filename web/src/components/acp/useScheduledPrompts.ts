import { useEffect, useRef, useState } from "react";

interface ScheduledPrompt {
  id: string;
  text: string;
  due_at: string | null;
  delivery_started?: boolean;
}

type ScheduledPromptAction =
  | { action: "create" | "edit"; id: string; text: string; due_at: string | null }
  | { action: "send_now" | "cancel"; id: string };

export function useScheduledPrompts(sessionId: string, active: boolean) {
  const url = `/api/sessions/${encodeURIComponent(sessionId)}/acp/scheduled-prompts`;
  const [snapshot, setSnapshot] = useState<{ sessionId: string; prompts: ScheduledPrompt[]; readAt: number }>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const version = useRef(0);
  const saving = useRef(false);

  useEffect(() => {
    if (!active) return;
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      const current = version.current;
      try {
        if (!saving.current && document.visibilityState !== "hidden") {
          const response = await fetch(url, { signal: controller.signal });
          if (response.ok) {
            const prompts = (await response.json()) as ScheduledPrompt[];
            if (Array.isArray(prompts) && current === version.current && !controller.signal.aborted) {
              setSnapshot({ sessionId, prompts, readAt: Date.now() });
            }
          }
        }
      } catch {
        // A disconnected view keeps the last known rows until the next refresh.
      } finally {
        if (!controller.signal.aborted) timer = setTimeout(() => void refresh(), 2500);
      }
    };
    void refresh();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [active, sessionId, url]);

  async function update(action: ScheduledPromptAction): Promise<boolean> {
    if (saving.current) return false;
    saving.current = true;
    version.current += 1;
    setPending(true);
    setError("");
    try {
      const response = await fetch(url, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(action),
      });
      if (!response.ok) {
        setError((await response.text()) || "Could not update the saved message.");
        return false;
      }
      const prompts = (await response.json()) as ScheduledPrompt[];
      setSnapshot({ sessionId, prompts, readAt: Date.now() });
      return true;
    } catch {
      setError("Could not reach the daemon. Check the saved messages and try again.");
      return false;
    } finally {
      saving.current = false;
      setPending(false);
    }
  }

  return {
    prompts: snapshot?.sessionId === sessionId ? snapshot.prompts : [],
    readAt: snapshot?.readAt ?? 0,
    pending,
    error,
    update,
  };
}
