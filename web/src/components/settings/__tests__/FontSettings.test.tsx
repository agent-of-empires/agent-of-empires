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

  it("clears the cached font when the stored value normalizes to the default", () => {
    seed({ terminalFontFamily: "Geist Mono" });
    window.localStorage.setItem(APP_FONT_STORAGE_KEY, '"Geist Mono", "Geist Mono"');
    render(<AppWithFontSettings />);
    expect(appFont()).toBe("");
    expect(cachedAppFont()).toBeNull();
  });

  it("offers bundled fonts, then only the system fonts detected here, each in its own font", () => {
    const { container } = render(<FontSettings />);
    const groups = Array.from(container.querySelectorAll("#font-family optgroup")).map((g) => [
      g.getAttribute("label"),
      Array.from(g.querySelectorAll("option")).map((o) => o.textContent),
    ]);
    expect(groups).toEqual([
      ["Bundled", ["Default (Geist Sans, Geist Mono)", "JetBrains Mono"]],
      ["Installed on this device", ["Menlo", "MesloLGS NF"]],
    ]);
    const menlo = container.querySelector('#font-family option[value="Menlo"]') as HTMLOptionElement;
    expect(menlo.style.fontFamily).toContain("Menlo");
    expect(container.querySelector("[data-testid=font-missing]")).toBeNull();
  });

  it("keeps a synced font this device lacks selected and says the default renders instead", () => {
    seed({ terminalFontFamily: "Fira Code" });
    const { container, getByTestId } = render(<FontSettings />);
    expect(select(container).value).toBe("Fira Code");
    expect(getByTestId("font-missing").textContent).toBe(
      "Fira Code isn't installed on this device, so this device uses Geist Mono.",
    );
  });

  it("maps a legacy free-text value to a listed font on read", () => {
    seed({ terminalFontFamily: "menlo" });
    const { container } = render(<FontSettings />);
    expect(select(container).value).toBe("Menlo");
  });
});
