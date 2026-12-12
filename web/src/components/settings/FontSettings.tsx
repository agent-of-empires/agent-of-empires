import { useWebSettings } from "../../hooks/useWebSettings";
import { CARD } from "../../lib/surfaces";
import { FontPicker } from "./FontPicker";

export function FontSettings() {
  const { settings, update } = useWebSettings();
  return (
    <div className={`${CARD} py-4`}>
      <FontPicker
        value={settings.terminalFontFamily}
        onChange={(terminalFontFamily) => update({ terminalFontFamily })}
      />
    </div>
  );
}
