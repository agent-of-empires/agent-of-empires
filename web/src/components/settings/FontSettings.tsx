import { useWebSettings } from "../../hooks/useWebSettings";
import { CARD } from "../../lib/surfaces";
import { FontPicker } from "./FontPicker";
import { SettingsGroup } from "./SettingsGroup";

export function FontSettings() {
  const { settings, update } = useWebSettings();
  return (
    <SettingsGroup title="Font" description="The font this dashboard uses, its terminal included.">
      <div className={`${CARD} py-4`}>
        <FontPicker
          value={settings.terminalFontFamily}
          onChange={(terminalFontFamily) => update({ terminalFontFamily })}
        />
      </div>
    </SettingsGroup>
  );
}
