import { ChevronLeft } from "lucide-react";

import { pageBackRef } from "../lib/pageBackFocus";
import { HOME_TERMINAL } from "../lib/pairedShells";
import { ErrorCount } from "./ErrorBar";
import { PairedShellPane } from "./PairedTerminal";

/** The home terminal over the whole page, for a phone, which has no room for the panel. */
export function HomeTerminalPage({
  available,
  ownHeader,
  onBack,
}: {
  /** False on a read-only or CityHall Daemon, which offers none. */
  available: boolean;
  /** A phone's page heads itself; a wide screen's title is in the top bar. */
  ownHeader: boolean;
  onBack: () => void;
}) {
  return (
    <div className="home-indicator-clearance flex-1 min-h-0 flex flex-col">
      {ownHeader && (
        <div className="shrink-0 bg-surface-900 flex items-center gap-3 px-4 py-2">
          <button
            ref={pageBackRef}
            data-page-back=""
            type="button"
            onClick={onBack}
            aria-label="Back"
            className="relative tap-44 w-10 h-10 shrink-0 flex items-center justify-center rounded-full float-control text-text-secondary cursor-pointer active:scale-95 transition-transform"
          >
            <ChevronLeft className="size-5" strokeWidth={1.75} aria-hidden />
          </button>
          <h1 className="min-w-0 truncate text-[17px] font-semibold text-text-primary">{HOME_TERMINAL.title}</h1>
          <div className="ml-auto empty:hidden">
            <ErrorCount />
          </div>
        </div>
      )}
      {available ? (
        <PairedShellPane session={HOME_TERMINAL} readOnly={false} />
      ) : (
        <p className="flex-1 flex items-center justify-center px-6 text-center text-meta text-text-secondary">
          This server doesn&apos;t offer a terminal.
        </p>
      )}
    </div>
  );
}
