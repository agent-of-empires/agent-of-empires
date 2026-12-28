import { useEffect, useState } from "react";
import { containerRemovalBus } from "../lib/containerRemoval";
import { ConfirmCreateDialog } from "./session-wizard/ConfirmCreateDialog";

type Waiting = { reason: string; id: number; answer: (remove: boolean) => void };

let nextId = 0;

/** Asks before a change goes on without a Session's container, removed or left behind. */
export function ContainerRemovalPrompt() {
  const [waiting, setWaiting] = useState<Waiting[]>([]);

  useEffect(() => {
    containerRemovalBus.ask = (reason) =>
      new Promise((answer) => setWaiting((queue) => [...queue, { reason, id: nextId++, answer }]));
    return () => {
      containerRemovalBus.ask = null;
    };
  }, []);

  const current = waiting[0];
  if (!current) return null;
  const answer = (remove: boolean) => {
    current.answer(remove);
    setWaiting((queue) => queue.slice(1));
  };
  return (
    <ConfirmCreateDialog
      key={current.id}
      id="container-removal"
      title="Continue without this container?"
      confirmLabel="Continue"
      cancelLabel="Cancel"
      busyLabel="Working…"
      deliberate
      tone="danger"
      // Over the sidebar's dialogs, which wait for the answer.
      layer="z-[70]"
      onConfirm={() => answer(true)}
      onCancel={() => answer(false)}
    >
      <p className="text-[13px] md:text-body text-text-secondary">{current.reason}</p>
    </ConfirmCreateDialog>
  );
}
