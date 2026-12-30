import { useMemo } from "react";

import { detectInstalledFonts } from "../../lib/fontDetect";
import {
  BUNDLED_TERMINAL_FONTS,
  DEFAULT_TERMINAL_FONT,
  DEFAULT_TERMINAL_FONT_NAME,
  SYSTEM_TERMINAL_FONTS,
  terminalFontChoices,
  terminalFontStack,
} from "../../lib/terminalFonts";
import { FIELD_DESCRIPTION, FIELD_LABEL, INPUT } from "../../lib/surfaces";
import { FONT_ROW } from "./settingsSearchRows";

interface FontPickerProps {
  value: string;
  onChange: (value: string) => void;
}

export function FontPicker({ value, onChange }: FontPickerProps) {
  // Installed fonts don't change while the panel is open.
  const detected = useMemo(() => detectInstalledFonts(SYSTEM_TERMINAL_FONTS), []);
  const { installed, missing } = terminalFontChoices(value, detected);
  // Desktop Chromium and Firefox draw each option in its font; macOS and mobile native menus ignore it.
  const fontStyle = (family: string) => ({ fontFamily: terminalFontStack(family) ?? '"Geist Mono", monospace' });

  return (
    <div>
      <label htmlFor="font-family" className={FIELD_LABEL} data-settings-anchor={FONT_ROW.id}>
        {FONT_ROW.label}
      </label>
      <p className={FIELD_DESCRIPTION}>
        Font for the whole dashboard, terminals included. The default pairs Geist Sans with Geist Mono. Bundled fonts
        work everywhere; installed fonts are listed when this device has them, and the choice follows you to other
        devices. Powerline symbols and Nerd Font icons render with any of them.
      </p>
      <select
        id="font-family"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        style={fontStyle(missing ? DEFAULT_TERMINAL_FONT : value)}
        className={INPUT}
      >
        <optgroup label="Bundled">
          <option value={DEFAULT_TERMINAL_FONT} style={fontStyle(DEFAULT_TERMINAL_FONT)}>
            Default (Geist Sans, {DEFAULT_TERMINAL_FONT_NAME})
          </option>
          {BUNDLED_TERMINAL_FONTS.map((name) => (
            <option key={name} value={name} style={fontStyle(name)}>
              {name}
            </option>
          ))}
        </optgroup>
        {installed.length > 0 && (
          <optgroup label="Installed on this device">
            {installed.map((name) => (
              <option key={name} value={name} style={fontStyle(name)}>
                {name}
              </option>
            ))}
          </optgroup>
        )}
        {missing && (
          <optgroup label="Not on this device">
            <option value={missing}>{missing}</option>
          </optgroup>
        )}
      </select>
      {missing && (
        <p className="text-[13px] md:text-body text-status-warning-text mt-1" data-testid="font-missing">
          {missing} isn't installed on this device, so this device uses {DEFAULT_TERMINAL_FONT_NAME}.
        </p>
      )}
    </div>
  );
}
