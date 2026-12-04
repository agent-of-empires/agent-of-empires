import { useEffect, useState } from "react";
import { fetchCreateProgress } from "../lib/api";
import { creatingSession } from "../lib/creatingSessions";
import type { CreateProgress } from "../lib/types";
import { CreateProgressView } from "./session-wizard/CreateProgressView";

const POLL_MS = 700;

/** A Session still being created: its stage and `on_create` output when this tab sent the create. */
export function CreatingSessionView({ sessionId }: { sessionId: string }) {
  const entry = creatingSession(sessionId);
  const key = entry?.key;
  const [progress, setProgress] = useState<CreateProgress | null>(null);
  useEffect(() => {
    if (!key) return;
    let alive = true;
    const poll = () =>
      void fetchCreateProgress(key).then((p) => {
        if (alive && p) setProgress(p);
      });
    poll();
    const timer = setInterval(poll, POLL_MS);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, [key]);
  return (
    <div data-testid="creating-session" className="flex-1 min-h-0 flex flex-col p-4 md:p-6">
      <CreateProgressView progress={progress} waitingForUpdate={entry?.waitingForUpdate} />
    </div>
  );
}
