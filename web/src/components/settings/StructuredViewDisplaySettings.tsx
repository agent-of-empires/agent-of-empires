import { useState } from "react";
import { CARD, CAPTION, INPUT, ROWS } from "../../lib/surfaces";

import { useWebSettings } from "../../hooks/useWebSettings";
import {
  MAX_PERSISTENT_STRUCTURED_VIEWS,
  MIN_PERSISTENT_STRUCTURED_VIEWS,
  normalizePersistentStructuredViewLimit,
} from "../../lib/persistentStructuredViews";
import {
  MAX_STRUCTURED_HISTORY_WINDOW,
  MIN_STRUCTURED_HISTORY_WINDOW,
  normalizeStructuredHistoryWindow,
} from "../../lib/structuredHistoryWindow";
import { FontSizeControl } from "./FontSizeControl";
import { ToggleRow } from "./FormFields";
import { NumberRow } from "./UnitNumberField";
import { rowInputProps } from "./rowLabel";
import { PlainRow } from "./SettingRow";
import { isImeComposing } from "../../lib/ime";

/** Structured view display preferences, stored in `aoe-web-settings` (already clamped). */
export function StructuredViewDisplaySettings() {
  const { settings, update } = useWebSettings();
  const [historyDraft, setHistoryDraft] = useState<string | null>(null);

  const commitHistory = () => {
    if (historyDraft === null) return;
    const next = normalizeStructuredHistoryWindow(historyDraft.trim() === "" ? undefined : Number(historyDraft));
    update({ structuredHistoryWindow: next });
    setHistoryDraft(null);
  };

  return (
    <div>
      <h3 className={CAPTION}>Conversation display</h3>
      <div className={`${CARD} ${ROWS} overflow-hidden`}>
        <div className="py-3">
          <FontSizeControl
            label="Mobile font size"
            testIdPrefix="structured-mobile-font-size"
            value={settings.structuredMobileFontSize}
            onChange={(value) => update({ structuredMobileFontSize: value })}
            description="Font size for Structured View conversation content on mobile devices. Separate from the terminal font size, and shared with your other browsers like the rest of the dashboard preferences."
          />
        </div>

        <div className="py-3">
          <FontSizeControl
            label="Desktop font size"
            testIdPrefix="structured-desktop-font-size"
            value={settings.structuredDesktopFontSize}
            onChange={(value) => update({ structuredDesktopFontSize: value })}
            description="Font size for Structured View conversation content on desktop devices. Separate from the terminal font size, and shared with your other browsers like the rest of the dashboard preferences."
          />
        </div>

        {/* Its own input, not NumberField: an emptied field commits the default, not 0. */}
        <PlainRow
          label="Initial visible history (rows)"
          summary="Rows shown when a session opens; older rows load on request. Applies the next time a session opens."
          placement="number"
        >
          {(row) => (
            // The number cell has no width of its own, for numbers followed by a unit word; 88px as the others.
            <div className="w-[5.5rem]">
              <input
                type="number"
                {...rowInputProps(row)}
                min={MIN_STRUCTURED_HISTORY_WINDOW}
                max={MAX_STRUCTURED_HISTORY_WINDOW}
                step={1}
                value={historyDraft ?? settings.structuredHistoryWindow}
                onChange={(e) => setHistoryDraft(e.target.value)}
                onBlur={commitHistory}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !isImeComposing(e)) commitHistory();
                }}
                className={`${INPUT} text-right tabular-nums`}
              />
            </div>
          )}
        </PlainRow>

        <ToggleRow
          label="Keep conversations alive (Beta)"
          description="Keep recently viewed structured views mounted so switching back is instant. Each one stays connected and uses more browser memory."
          checked={settings.persistentStructuredViews}
          onChange={(v) => update({ persistentStructuredViews: v })}
        />

        {settings.persistentStructuredViews && (
          <NumberRow
            label="Conversation keep-alive limit"
            value={settings.maxPersistentStructuredViews}
            min={MIN_PERSISTENT_STRUCTURED_VIEWS}
            max={MAX_PERSISTENT_STRUCTURED_VIEWS}
            onChange={(v) => update({ maxPersistentStructuredViews: normalizePersistentStructuredViewLimit(v) })}
          />
        )}
      </div>
    </div>
  );
}
