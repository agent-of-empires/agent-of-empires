import type { ReactNode } from "react";
import { useWebSettings } from "../hooks/useWebSettings";
import { CARD, ROWS, SETTING_TAG } from "../lib/surfaces";
import {
  MAX_PERSISTENT_TERMINALS,
  MIN_PERSISTENT_TERMINALS,
  normalizePersistentTerminalLimit,
} from "../lib/persistentTerminals";
import { FontSizeControl } from "./settings/FontSizeControl";
import { ToggleField, ToggleRow } from "./settings/FormFields";
import { UnitNumberField } from "./settings/UnitNumberField";
import { PlainRow } from "./settings/SettingRow";
import { MobileKeysSettings } from "./settings/MobileKeysSettings";
import { SettingsGroup } from "./settings/SettingsGroup";
import {
  PHONE_FONT_ROW,
  COMPUTER_FONT_ROW,
  AUTO_KEYBOARD_ROW,
  KEEP_TERMINALS_ROW,
  TERMINAL_LIMIT_ROW,
  TERMINAL_SCROLLBAR_ROW,
} from "./settings/settingsSearchRows";

export function TerminalSettings({ renderPhoneKeys }: { renderPhoneKeys?: (rows: ReactNode) => ReactNode }) {
  const { settings, update } = useWebSettings();
  const maxPersistentTerminals = normalizePersistentTerminalLimit(settings.maxPersistentTerminals);
  const phoneKeys = (
    <>
      <MobileKeysSettings />
      <div data-settings-anchor={AUTO_KEYBOARD_ROW.id}>
        <ToggleRow
          label={AUTO_KEYBOARD_ROW.label}
          description="Open the phone keyboard automatically when selecting a Session."
          checked={settings.autoOpenKeyboard}
          onChange={(v) => update({ autoOpenKeyboard: v })}
        />
      </div>
    </>
  );

  return (
    <>
      <SettingsGroup title="Text" description="Font size for terminal Sessions, including tmux-backed ones.">
        <div className={`${CARD} ${ROWS} overflow-hidden`}>
          <div className="py-3">
            <div data-settings-anchor={PHONE_FONT_ROW.id}>
              <FontSizeControl
                label={PHONE_FONT_ROW.label}
                testIdPrefix="terminal-mobile-font-size"
                value={settings.mobileFontSize}
                onChange={(value) => update({ mobileFontSize: value })}
                description="Pinch the terminal with two fingers to zoom."
              />
            </div>
          </div>
          <div className="py-3">
            <div data-settings-anchor={COMPUTER_FONT_ROW.id}>
              <FontSizeControl
                label={COMPUTER_FONT_ROW.label}
                testIdPrefix="terminal-desktop-font-size"
                value={settings.desktopFontSize}
                onChange={(value) => update({ desktopFontSize: value })}
                description="Hold Ctrl and scroll over the terminal, or pinch on a trackpad, to zoom."
              />
            </div>
          </div>
        </div>
      </SettingsGroup>

      {renderPhoneKeys ? (
        renderPhoneKeys(phoneKeys)
      ) : (
        <SettingsGroup title="Phone keys" description="The keys and joystick above the phone keyboard.">
          <div className={`${CARD} ${ROWS} overflow-hidden`}>{phoneKeys}</div>
        </SettingsGroup>
      )}

      <SettingsGroup title="Switching Sessions" description="Keep recent terminals ready, at the cost of memory.">
        <div className={`${CARD} ${ROWS} overflow-hidden`}>
          <div data-settings-anchor={KEEP_TERMINALS_ROW.id}>
            <div data-settings-anchor={settings.persistentTerminals ? undefined : TERMINAL_LIMIT_ROW.id}>
              <PlainRow
                label={KEEP_TERMINALS_ROW.label}
                summary="Keep recently viewed terminals ready for faster switching."
                placement="toggle"
                meta={<span className={SETTING_TAG}>Beta</span>}
              >
                {(row) => (
                  <ToggleField
                    label={KEEP_TERMINALS_ROW.label}
                    checked={settings.persistentTerminals}
                    onChange={(v) => update({ persistentTerminals: v })}
                    row={row}
                  />
                )}
              </PlainRow>
            </div>
          </div>

          {settings.persistentTerminals && (
            <div data-settings-anchor={TERMINAL_LIMIT_ROW.id}>
              <PlainRow label={TERMINAL_LIMIT_ROW.label} placement="number">
                {(row) => (
                  <div className="flex items-center gap-2">
                    <UnitNumberField
                      label={TERMINAL_LIMIT_ROW.label}
                      value={maxPersistentTerminals}
                      min={MIN_PERSISTENT_TERMINALS}
                      max={MAX_PERSISTENT_TERMINALS}
                      onChange={(v) => update({ maxPersistentTerminals: normalizePersistentTerminalLimit(v) })}
                      row={row}
                    />
                    <span className="text-sm text-text-secondary">terminals</span>
                  </div>
                )}
              </PlainRow>
            </div>
          )}

          <div data-settings-anchor={TERMINAL_SCROLLBAR_ROW.id}>
            <ToggleRow
              label={TERMINAL_SCROLLBAR_ROW.label}
              description="Show scroll arrows and a drag handle beside full-screen apps. Hidden on touch devices."
              checked={settings.showForwardScrollbar}
              onChange={(v) => update({ showForwardScrollbar: v })}
            />
          </div>
        </div>
      </SettingsGroup>
    </>
  );
}
