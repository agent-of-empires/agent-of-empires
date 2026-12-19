import { useWebSettings } from "../../hooks/useWebSettings";
import { CARD } from "../../lib/surfaces";
import { setSidebarCountsShown, useSidebarCountsShown } from "../../lib/sidebarCounts";
import { CheckboxRow } from "./FormFields";
import { SIDEBAR_COUNTS_ROW } from "./settingsSearchRows";

/// Per-browser Layout preferences; the auto-open defaults are Daemon settings rendered beside these.
export function PanelsSettings() {
  const { settings, update } = useWebSettings();
  const countsShown = useSidebarCountsShown();

  return (
    <div className={`${CARD} space-y-4 py-3`}>
      <CheckboxRow
        anchor={SIDEBAR_COUNTS_ROW.id}
        title={SIDEBAR_COUNTS_ROW.label}
        description="Show how many Sessions need you on the sidebar button and the sidebar's headers. Applies to this browser."
        checked={countsShown}
        onChange={setSidebarCountsShown}
      />
      <CheckboxRow
        title="Edit project text files"
        description="Allow editing existing UTF-8 text files in the Files pane. Saves refuse changes made on disk since opening."
        checked={settings.fileEditing}
        onChange={(v) => update({ fileEditing: v })}
      />
    </div>
  );
}
