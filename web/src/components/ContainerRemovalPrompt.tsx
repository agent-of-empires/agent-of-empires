import { useEffect, useState } from "react";
import { containerRemovalBus } from "../lib/containerRemoval";
import { ConfirmCreateDialog } from "./session-wizard/ConfirmCreateDialog";

type Waiting = { reason: string; leave: boolean; id: number; answer: (agreed: boolean) => void };

let nextId = 0;

/** Asks before a change costs a Session its container, removed or left behind. */
export function ContainerRemovalPrompt() {
  const [waiting, setWaiting] = useState<Waiting[]>([]);

  useEffect(() => {
    containerRemovalBus.ask = (reason, leave) =>
      new Promise((answer) => setWaiting((queue) => [...queue, { reason, leave, id: nextId++, answer }]));
    return () => {
      containerRemovalBus.ask = null;
    };
  }, []);

  const current = waiting[0];
  if (!current) return null;
  const answer = (agreed: boolean) => {
    current.answer(agreed);
    setWaiting((queue) => queue.slice(1));
  };
  return (
    <ConfirmCreateDialog
      key={current.id}
      id="container-removal"
      title={current.leave ? "Leave the container behind?" : "Remove the container?"}
      confirmLabel={current.leave ? "Leave container" : "Remove container"}
      cancelLabel={current.leave ? "Cancel" : "Keep container"}
      busyLabel={current.leave ? "Working…" : "Removing…"}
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
