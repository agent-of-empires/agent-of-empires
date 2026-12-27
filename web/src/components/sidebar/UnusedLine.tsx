import { useState } from "react";
import { archiveUnusedSessions, fetchSettings, updateSettings } from "../../lib/api";
import { REJECTED_ERROR, UNCERTAIN_ERROR } from "../../lib/settingsStore";
import { reportError, reportInfo, toastBus } from "../../lib/toastBus";

const BUTTON =
  "shrink-0 max-md:h-11 px-1 rounded text-text-secondary hover:text-text-primary cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

const countSessions = (count: number) => `${count} ${count === 1 ? "Session" : "Sessions"}`;

interface Props {
  ids: string[];
  offline: boolean;
  onRefresh?: () => void;
}

/** Archives the Sessions the Daemon marks as unused in one click. */
export function UnusedLine({ ids, offline, onRefresh }: Props) {
  const [busy, setBusy] = useState(false);
  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    await action();
    setBusy(false);
  };

  const save = async (setting: unknown, onSaved?: () => void) => {
    const outcome = await updateSettings({ session: { unused_sessions: setting } });
    if (outcome !== "committed") {
      reportError(outcome === "rejected" ? REJECTED_ERROR : UNCERTAIN_ERROR);
      return;
    }
    onRefresh?.();
    onSaved?.();
  };
  const archiveAutomatically = () =>
    void save("mark_and_archive", () => reportInfo("Unused Sessions are now archived after 7 days"));

  const stopMarking = async () => {
    const before = (await fetchSettings())?.session?.unused_sessions;
    const done = "Unused Sessions are no longer marked";
    await save("off", () => {
      if (before) toastBus.handler?.infoAction(done, "Undo", () => void save(before));
      else reportInfo(done);
    });
  };

  const archiveAll = async () => {
    const outcome = await archiveUnusedSessions(ids);
    onRefresh?.();
    if (!outcome) {
      reportError("AoE didn't answer, so some Sessions may be archived already. Check the list before you try again.");
      return;
    }
    if (outcome.failed.length > 0) {
      const failed = countSessions(outcome.failed.length);
      reportError(`Could not archive ${failed}, still in the list. Try again in a moment.`);
    }
    if (outcome.archived.length === 0) return;
    const done = `Archived ${countSessions(outcome.archived.length)}`;
    if (outcome.automatic) reportInfo(done);
    else toastBus.handler?.infoAction(done, "Archive automatically", archiveAutomatically);
  };

  return (
    <div
      role="group"
      aria-label="Unused Sessions"
      data-testid="sidebar-unused"
      className="px-2.5 pb-1 flex flex-wrap items-center gap-x-2 text-[12px] md:text-meta text-text-muted"
    >
      <span className="mr-auto" title="Not used for 3 days or longer. Archiving deletes nothing.">
        {ids.length} unused
      </span>
      <span className="-mx-1 flex gap-x-1">
        <button type="button" disabled={busy || offline} onClick={() => run(archiveAll)} className={BUTTON}>
          {ids.length === 1 ? "Archive" : "Archive all"}
        </button>
        <button type="button" disabled={busy || offline} onClick={() => run(stopMarking)} className={BUTTON}>
          Don&apos;t mark these
        </button>
      </span>
    </div>
  );
}
