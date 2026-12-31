import { useWebSettings } from "../../hooks/useWebSettings";
import { ROWS } from "../../lib/surfaces";
import { ToggleRow } from "./FormFields";
import { SPLIT_DIFF_ROW, TREE_DIFF_ROW } from "./settingsSearchRows";

/// Per-browser diff preferences, also reachable from the diff view.
export function DiffSettings() {
  const { settings, update } = useWebSettings();

  return (
    <div>
      <div className={ROWS}>
        <div data-settings-anchor={SPLIT_DIFF_ROW.id}>
          <ToggleRow
            label={SPLIT_DIFF_ROW.label}
            description="Show diffs in a split (side-by-side) layout instead of unified. On narrow screens the diff falls back to unified automatically."
            checked={settings.diffViewLayout === "split"}
            onChange={(v) => update({ diffViewLayout: v ? "split" : "unified" })}
          />
        </div>
        <div data-settings-anchor={TREE_DIFF_ROW.id}>
          <ToggleRow
            label={TREE_DIFF_ROW.label}
            description="Group changed files into a collapsible directory tree. Turn off for a flat list of file paths."
            checked={settings.diffViewMode === "tree"}
            onChange={(v) => update({ diffViewMode: v ? "tree" : "flat" })}
          />
        </div>
      </div>
    </div>
  );
}
