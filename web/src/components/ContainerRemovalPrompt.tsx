import { useEffect, useState } from "react";
import { containerRemovalBus, type ContainerRemovalAsk } from "../lib/containerRemoval";
import { ConfirmCreateDialog } from "./session-wizard/ConfirmCreateDialog";

type Waiting = ContainerRemovalAsk & { id: number; answer: (remove: boolean) => void };

let nextId = 0;

/** Asks before a rename, an attached project or a move to the trash removes a Session's container. */
export function ContainerRemovalPrompt() {
  const [waiting, setWaiting] = useState<Waiting[]>([]);

  useEffect(() => {
    containerRemovalBus.ask = (ask) =>
      new Promise((answer) => setWaiting((queue) => [...queue, { ...ask, id: nextId++, answer }]));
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
  const many = current.sessions > 1;
  return (
    <ConfirmCreateDialog
      key={current.id}
      id="container-removal"
      title={many ? "Remove the containers?" : "Remove the container?"}
      confirmLabel={many ? "Remove containers" : "Remove container"}
      cancelLabel={many ? "Keep containers" : "Keep container"}
      busyLabel="Removing…"
      deliberate
      tone="danger"
      // Over the sidebar's dialogs, which wait for the answer.
      layer="z-[70]"
      onConfirm={() => answer(true)}
      onCancel={() => answer(false)}
    >
      {many && (
        <p className="text-[13px] md:text-body text-text-secondary">This applies to {current.sessions} Sessions.</p>
      )}
      <p className="text-[13px] md:text-body text-text-secondary">{current.reason}</p>
    </ConfirmCreateDialog>
  );
}
