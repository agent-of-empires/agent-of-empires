import { useCallback, useContext, useId, useLayoutEffect, useState, type ReactNode } from "react";
import { ChevronRight } from "lucide-react";

import { TERMINAL_APP_TITLE } from "../../lib/settingRow";
import { CARD } from "../../lib/surfaces";
import { FoldsContext, type FoldEntry, type FoldKind, type Folds } from "./foldsContext";
import { SettingsGroup } from "./SettingsGroup";

const FOLDS: Record<FoldKind, { title: string; description: string }> = {
  advanced: { title: "Advanced", description: "Rarely needed." },
  terminal: { title: TERMINAL_APP_TITLE, description: "These don't change this dashboard." },
};

/** One block's place in an open fold; it reports its element so the block can portal its rows in. */
function FoldHost({ hostKey, report }: { hostKey: string; report: (key: string, el: HTMLElement | null) => void }) {
  const [el, setEl] = useState<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    report(hostKey, el);
    return () => report(hostKey, null);
  }, [hostKey, el, report]);
  return <div ref={setEl} className="divide-y divide-surface-700/40" />;
}

/** A Settings page's Advanced and Terminal app sections, under its blocks or at its SettingsFoldsOutlet. Each holds
 *  every block's rows of its kind, in page order, behind one quiet line. */
export function SettingsFolds({ children }: { children: ReactNode }) {
  const [entries, setEntries] = useState<ReadonlyMap<string, FoldEntry>>(new Map());
  // A click sets a fold open or shut; until then, it opens when a link targets one of its rows.
  const [chosen, setChosen] = useState<Partial<Record<FoldKind, boolean>>>({});
  const [hosts, setHosts] = useState<Readonly<Record<string, HTMLElement>>>({});
  const [outletClaimed, claimOutlet] = useState(false);
  const id = useId();

  const register = useCallback((id: string, entry: FoldEntry | null) => {
    setEntries((prev) => {
      if (!entry && !prev.has(id)) return prev;
      const next = new Map(prev);
      if (entry) next.set(id, entry);
      else next.delete(id);
      return next;
    });
  }, []);
  const report = useCallback((key: string, el: HTMLElement | null) => {
    setHosts((prev) => {
      if ((prev[key] ?? null) === el) return prev;
      const next = { ...prev };
      if (el) next[key] = el;
      else delete next[key];
      return next;
    });
  }, []);

  // Page order, from where each block's marker sits; a block that appears late still lands in its place.
  const ordered = [...entries].sort(([, a], [, b]) =>
    a.marker.compareDocumentPosition(b.marker) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1,
  );
  const terminalRows = ordered.reduce((n, [, e]) => n + e.terminal.length, 0);
  const isOpen = (kind: FoldKind) => chosen[kind] ?? ordered.some(([, e]) => e.target === kind);
  const openAdvanced = isOpen("advanced");
  const openTerminal = isOpen("terminal");

  const value: Folds = {
    register,
    terminalRows,
    claimOutlet,
    outletClaimed,
    renderFolds: () => (
      <>
        {fold("advanced")}
        {fold("terminal")}
      </>
    ),
    host: (kind, id) => ((kind === "advanced" ? openAdvanced : openTerminal) ? (hosts[`${kind}:${id}`] ?? null) : null),
  };

  const fold = (kind: FoldKind) => {
    const blocks = ordered.filter(([, e]) => e[kind].length > 0);
    const labels = blocks.flatMap(([, e]) => e[kind]);
    if (labels.length === 0 || (kind === "terminal" && labels.length === 1)) return null;
    const open = isOpen(kind);
    const line = open ? (
      kind === "terminal" ? (
        "Hide terminal app settings"
      ) : (
        "Show fewer settings"
      )
    ) : kind === "terminal" ? (
      "Show terminal app settings"
    ) : labels.length === 1 ? (
      <>
        Show 1 more setting <span className="text-text-secondary">{labels[0]}</span>
      </>
    ) : (
      `Show ${labels.length} more settings`
    );
    const cardId = `${id}-${kind}`;
    return (
      <SettingsGroup {...FOLDS[kind]} testId={`settings-fold-${kind}`}>
        <button
          type="button"
          aria-expanded={open}
          aria-controls={open ? cardId : undefined}
          onClick={() => setChosen((prev) => ({ ...prev, [kind]: !open }))}
          className="flex min-h-11 md:min-h-8 items-center gap-2 text-left text-[13.5px] text-text-primary hover:text-text-bright cursor-pointer"
        >
          <ChevronRight
            className={`h-3 w-3 shrink-0 text-text-secondary transition-transform ${open ? "rotate-90" : ""}`}
            aria-hidden
          />
          <span>{line}</span>
        </button>
        {open && (
          <div id={cardId} className={`${CARD} overflow-hidden divide-y divide-surface-700/40`}>
            {blocks.map(([blockId]) => (
              <FoldHost key={blockId} hostKey={`${kind}:${blockId}`} report={report} />
            ))}
          </div>
        )}
      </SettingsGroup>
    );
  };

  return (
    <FoldsContext.Provider value={value}>
      {children}
      {!outletClaimed && value.renderFolds()}
    </FoldsContext.Provider>
  );
}

/** Where a page shows its folds when blocks that aren't settings, such as About or a log, follow its last settings
 *  block. */
export function SettingsFoldsOutlet() {
  const folds = useContext(FoldsContext);
  const claim = folds?.claimOutlet;
  useLayoutEffect(() => {
    if (!claim) return;
    claim(true);
    return () => claim(false);
  }, [claim]);
  return folds?.outletClaimed ? folds.renderFolds() : null;
}
