import { useWebSettings } from "../../hooks/useWebSettings";
import { CheckboxRow } from "./FormFields";
import { SPLIT_DIFF_ROW, TREE_DIFF_ROW } from "./settingsSearchRows";

/// Per-browser diff preferences, also reachable from the diff view.
export function DiffSettings() {
  const { settings, update } = useWebSettings();

  return (
    <div>
      <div className="space-y-4">
        <CheckboxRow
          anchor={SPLIT_DIFF_ROW.id}
          title={SPLIT_DIFF_ROW.label}
          description="Show diffs in a split (side-by-side) layout instead of unified. On narrow screens the diff falls back to unified automatically."
          checked={settings.diffViewLayout === "split"}
          onChange={(v) => update({ diffViewLayout: v ? "split" : "unified" })}
        />
        <CheckboxRow
          anchor={TREE_DIFF_ROW.id}
          title={TREE_DIFF_ROW.label}
          description="Group changed files into a collapsible directory tree. Turn off for a flat list of file paths."
          checked={settings.diffViewMode === "tree"}
          onChange={(v) => update({ diffViewMode: v ? "tree" : "flat" })}
        />
      </div>
    </div>
  );
}
