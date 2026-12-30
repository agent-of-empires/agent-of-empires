import { ChevronLeft } from "lucide-react";
import { useEffect } from "react";
import { createPortal } from "react-dom";
import { useHeaderPageSlot } from "../../lib/headerSlot";
import { pageBackRef } from "../../lib/pageBackFocus";
import { SettingsSearch } from "./SettingsSearch";
import { ErrorCount } from "../ErrorBar";
import type { SettingsFieldDescriptor } from "../../lib/types";
import type { SettingsSearchHit } from "./settingsSearchIndex";
import type { SettingsSearchRow } from "./settingsSearchRows";
import type { SidebarItem } from "./settingsSidebar";
import { SETTINGS_BACK_EVENT, SETTINGS_TITLE_ID } from "./settingsSubPage";

interface Props {
  onClose: () => void;
  saving: boolean;
  saveError: string | null;
  schema: SettingsFieldDescriptor[];
  sidebar: readonly SidebarItem[];
  plugins?: readonly { id: string; name: string }[];
  searchRows: readonly SettingsSearchRow[];
  schemaLoading: boolean;
  onSearchJump: (hit: SettingsSearchHit) => void;
  /** Set on a tab page: a phone's back returns to the section list instead of closing. */
  onBackToList?: () => void;
  /** The open section's name, which a phone's header titles its page with. */
  sectionLabel: string;
  /** The back button's name when it returns to a page other than the section list. */
  backLabel?: string;
}

function SaveState({ saving, saveError }: Pick<Props, "saving" | "saveError">) {
  return (
    <>
      {saving && <span className="text-meta text-text-secondary shrink-0">Saving…</span>}
      {saveError && (
        <span
          data-testid="settings-header-save-error"
          className="text-[12px] md:text-meta text-status-error truncate min-w-0"
        >
          {saveError}
        </span>
      )}
    </>
  );
}

/**
 * A phone heads Settings as it heads the session list: a round back button beside a large title, and on the
 * section list a search pill under it. A wide screen has no row of its own: the app header shows Back and the
 * title, and this puts the save state and search in its middle.
 */
export function SettingsHeader({
  onClose,
  saving,
  saveError,
  schema,
  sidebar,
  plugins,
  searchRows,
  schemaLoading,
  onSearchJump,
  onBackToList,
  sectionLabel,
  backLabel,
}: Props) {
  const slot = useHeaderPageSlot();
  const goBack = onBackToList ?? onClose;
  useEffect(() => {
    if (slot) return;
    window.addEventListener(SETTINGS_BACK_EVENT, goBack);
    return () => window.removeEventListener(SETTINGS_BACK_EVENT, goBack);
  }, [slot, goBack]);
  if (slot) {
    return createPortal(
      <>
        <SaveState saving={saving} saveError={saveError} />
        <div className="flex-1 min-w-0 max-w-sm">
          <SettingsSearch
            schema={schema}
            sidebar={sidebar}
            plugins={plugins}
            rows={searchRows}
            loading={schemaLoading}
            onJump={onSearchJump}
          />
        </div>
      </>,
      slot,
    );
  }
  return (
    <div
      data-testid="settings-header"
      className="shrink-0 bg-surface-900 flex flex-wrap items-center gap-x-3 gap-y-3 px-4 pt-3 pb-3"
    >
      <button
        // Only the Back that closes Settings has a twin in the wide header.
        ref={onBackToList ? undefined : pageBackRef}
        data-page-back=""
        type="button"
        onClick={goBack}
        aria-label={onBackToList ? (backLabel ?? "All settings") : "Back"}
        className="relative tap-44 w-10 h-10 shrink-0 flex items-center justify-center rounded-full float-control text-text-secondary cursor-pointer active:scale-95 transition-transform"
      >
        <ChevronLeft className="size-5" strokeWidth={1.75} aria-hidden />
      </button>
      <h1
        id={SETTINGS_TITLE_ID}
        tabIndex={-1}
        className="min-w-0 truncate text-[22px] font-semibold text-text-primary focus:outline-none"
      >
        {onBackToList ? sectionLabel : "Settings"}
      </h1>
      <SaveState saving={saving} saveError={saveError} />
      <div className="ml-auto empty:hidden">
        <ErrorCount />
      </div>
      {/* The list's search takes its own row under the title; a section page drops it. */}
      <div className={`basis-full ${onBackToList ? "hidden" : ""}`}>
        <SettingsSearch
          schema={schema}
          sidebar={sidebar}
          plugins={plugins}
          rows={searchRows}
          loading={schemaLoading}
          onJump={onSearchJump}
        />
      </div>
    </div>
  );
}
