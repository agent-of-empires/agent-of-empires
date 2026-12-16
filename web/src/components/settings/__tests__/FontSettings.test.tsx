// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@testing-library/react";
import { APP_FONT_STORAGE_KEY, useAppFont } from "../../../hooks/useAppFont";
import { FontSettings } from "../FontSettings";

vi.mock("../../../lib/fontDetect", () => ({
  detectInstalledFonts: () => ["Menlo", "MesloLGS NF"],
}));

const KEY = "aoe-web-settings";

function readStored(): Record<string, unknown> {
  const raw = window.localStorage.getItem(KEY);
  return raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
}

function seed(settings: Record<string, unknown>) {
  window.localStorage.setItem(KEY, JSON.stringify(settings));
}

function AppWithFontSettings() {
  useAppFont();
  return <FontSettings />;
}

const select = (container: HTMLElement) => container.querySelector("#font-family") as HTMLSelectElement;
const appFont = () => document.documentElement.style.getPropertyValue("--aoe-app-font");
const cachedAppFont = () => window.localStorage.getItem(APP_FONT_STORAGE_KEY);

beforeEach(() => {
  window.localStorage.clear();
  document.documentElement.style.removeProperty("--aoe-app-font");
});

describe("FontSettings", () => {
  it("a picked font applies to the whole app and is cached for the bootstrap; the default clears both", () => {
    const { container } = render(<AppWithFontSettings />);
    expect(appFont()).toBe("");

    fireEvent.change(select(container), { target: { value: "JetBrains Mono" } });
    expect(readStored().terminalFontFamily).toBe("JetBrains Mono");
    expect(appFont()).toBe('"JetBrains Mono", "Geist Mono"');
    expect(cachedAppFont()).toBe('"JetBrains Mono", "Geist Mono"');

    fireEvent.change(select(container), { target: { value: "" } });
    expect(readStored().terminalFontFamily).toBe("");
    expect(appFont()).toBe("");
    expect(cachedAppFont()).toBeNull();
  });

  it("maps a legacy free-text value to a listed font on read", () => {
    seed({ terminalFontFamily: "menlo" });
    const { container } = render(<FontSettings />);
    expect(select(container).value).toBe("Menlo");
  });
});
