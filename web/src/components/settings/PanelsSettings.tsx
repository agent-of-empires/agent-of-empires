import { useWebSettings } from "../../hooks/useWebSettings";
import { CARD } from "../../lib/surfaces";
import { ToggleRow } from "./FormFields";

/// Per-browser Panels preferences; the auto-open defaults are Daemon settings rendered beside these.
export function PanelsSettings() {
  const { settings, update } = useWebSettings();

  return (
    <div className={`${CARD} overflow-hidden`}>
      <ToggleRow
        label="Edit project files"
        description="Allow editing UTF-8 text files, and creating, renaming, moving and deleting files in the Files pane. Saves refuse changes made on disk since opening."
        checked={settings.fileEditing}
        onChange={(v) => update({ fileEditing: v })}
      />
    </div>
  );
}
