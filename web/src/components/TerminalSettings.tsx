import { useWebSettings } from "../hooks/useWebSettings";
import { CARD, ROWS } from "../lib/surfaces";
import {
  MAX_PERSISTENT_TERMINALS,
  MIN_PERSISTENT_TERMINALS,
  normalizePersistentTerminalLimit,
} from "../lib/persistentTerminals";
import { FontSizeControl } from "./settings/FontSizeControl";
import { ToggleRow } from "./settings/FormFields";
import { NumberRow } from "./settings/UnitNumberField";
import { MobileKeysSettings } from "./settings/MobileKeysSettings";
import { SettingsGroup } from "./settings/SettingsGroup";

export function TerminalSettings() {
  const { settings, update } = useWebSettings();
  const maxPersistentTerminals = normalizePersistentTerminalLimit(settings.maxPersistentTerminals);

  return (
    <SettingsGroup title="This browser" description="Font sizes, the keyboard and the key row above it.">
      <div className={`${CARD} ${ROWS} overflow-hidden`}>
        <div className="py-3">
          <FontSizeControl
            label="Mobile font size"
            testIdPrefix="terminal-mobile-font-size"
            value={settings.mobileFontSize}
            onChange={(value) => update({ mobileFontSize: value })}
            description="Font size for web terminal sessions on mobile devices, including tmux-backed sessions. Pinch the terminal with two fingers to zoom; the new size is saved here."
          />
        </div>

        <div className="py-3">
          <FontSizeControl
            label="Desktop font size"
            testIdPrefix="terminal-desktop-font-size"
            value={settings.desktopFontSize}
            onChange={(value) => update({ desktopFontSize: value })}
            description="Font size for web terminal sessions on desktop, including tmux-backed sessions. Hold Ctrl and scroll over the terminal (or pinch on a trackpad) to zoom; the new size is saved here."
          />
        </div>

        <ToggleRow
          label="Auto-open keyboard on mobile"
          description="Open the soft keyboard when you select a session. Turn off for monitoring-first workflows."
          checked={settings.autoOpenKeyboard}
          onChange={(v) => update({ autoOpenKeyboard: v })}
        />

        <ToggleRow
          label="Keep terminals alive (Beta)"
          description="Keep recently viewed web terminals mounted for faster switching across many sessions. Uses more browser memory and keeps extra terminal connections open."
          checked={settings.persistentTerminals}
          onChange={(v) => update({ persistentTerminals: v })}
        />

        {settings.persistentTerminals && (
          <NumberRow
            label="Terminal keep-alive limit"
            description="Higher limits improve switching across large workspaces but keep more total terminal renderers, sockets, and tmux attachments alive."
            value={maxPersistentTerminals}
            min={MIN_PERSISTENT_TERMINALS}
            max={MAX_PERSISTENT_TERMINALS}
            onChange={(v) => update({ maxPersistentTerminals: normalizePersistentTerminalLimit(v) })}
          />
        )}

        <ToggleRow
          label="Scrollbar for full-screen apps"
          description="Show scroll arrows and a drag handle beside agents that use the whole screen and take mouse input. Uses a few terminal columns; hidden on touch devices."
          checked={settings.showForwardScrollbar}
          onChange={(v) => update({ showForwardScrollbar: v })}
        />

        <MobileKeysSettings />
      </div>
    </SettingsGroup>
  );
}
