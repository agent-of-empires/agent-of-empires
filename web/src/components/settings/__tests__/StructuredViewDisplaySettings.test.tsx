// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { StructuredViewDisplaySettings } from "../StructuredViewDisplaySettings";
import { getWebSettingsSnapshot } from "../../../hooks/useWebSettings";

const KEY = "aoe-web-settings";

function readStored(): Record<string, unknown> {
  const raw = window.localStorage.getItem(KEY);
  return raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
}

beforeEach(() => {
  window.localStorage.clear();
});

afterEach(cleanup);

describe("StructuredViewDisplaySettings localStorage contract", () => {
  it("keeps conversations alive off by default, and refuses a limit outside its range once enabled", () => {
    const { getByRole, queryByLabelText, getByLabelText, getByText } = render(<StructuredViewDisplaySettings />);
    expect(queryByLabelText("Conversation keep-alive limit")).toBeNull();

    fireEvent.click(getByRole("switch", { name: /Keep conversations alive/ }));
    expect(readStored().persistentStructuredViews).toBe(true);

    const limit = getByLabelText("Conversation keep-alive limit");
    fireEvent.change(limit, { target: { value: "4" } });
    fireEvent.blur(limit);
    expect(readStored().maxPersistentStructuredViews).toBe(4);
    fireEvent.change(limit, { target: { value: "99" } });
    expect(getByText("From 1 to 5")).toBeTruthy();
    fireEvent.blur(limit);
    expect(readStored().maxPersistentStructuredViews).toBe(4);
  });

  it("backfills settings saved before these fields existed, and clamps junk", () => {
    const cases: Array<[unknown, unknown, number, number]> = [
      // [stored mobile, stored desktop, expected mobile, expected desktop]
      [undefined, undefined, 14, 14], // pre-existing settings blob
      [0, -5, 6, 6], // a zero/negative size must never reach CSS
      ["9999", 1e9, 28, 28], // absurd values clamp to the max
      ["16", "13", 16, 13], // stringy but sane values coerce
      [Number.NaN, "not a number", 14, 14], // NaN falls back to the default
      [12.4, 12.6, 12, 13], // fractional values round
    ];
    for (const [mobile, desktop, expectedMobile, expectedDesktop] of cases) {
      window.localStorage.setItem(
        KEY,
        JSON.stringify({ mobileFontSize: 8, structuredMobileFontSize: mobile, structuredDesktopFontSize: desktop }),
      );
      const { getByTestId } = render(<StructuredViewDisplaySettings />);
      const label = `${String(mobile)}/${String(desktop)}`;
      expect((getByTestId("structured-mobile-font-size-slider") as HTMLInputElement).value, label).toBe(
        String(expectedMobile),
      );
      expect((getByTestId("structured-desktop-font-size-slider") as HTMLInputElement).value, label).toBe(
        String(expectedDesktop),
      );
      cleanup();
    }
  });

  it("commits the initial history window on blur or Enter, clamped, backfilling 150 for old blobs", () => {
    window.localStorage.setItem(KEY, JSON.stringify({ mobileFontSize: 8 }));
    const { getByLabelText } = render(<StructuredViewDisplaySettings />);
    const input = getByLabelText("Initial visible history (rows)") as HTMLInputElement;
    expect(input.value).toBe("150");

    // Type digit by digit: no intermediate value may be clamped or stored.
    for (const partial of ["3", "30", "300"]) {
      fireEvent.change(input, { target: { value: partial } });
      expect(input.value).toBe(partial);
    }
    expect(readStored().structuredHistoryWindow).toBeUndefined();
    fireEvent.blur(input);
    expect(readStored().structuredHistoryWindow).toBe(300);

    for (const [typed, expected] of [
      ["5", 50],
      ["9999", 1000],
      ["", 150],
    ] as const) {
      fireEvent.change(input, { target: { value: typed } });
      fireEvent.blur(input);
      expect(readStored().structuredHistoryWindow, typed).toBe(expected);
      expect(input.value).toBe(String(expected));
    }

    fireEvent.change(input, { target: { value: "200" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(readStored().structuredHistoryWindow).toBe(200);

    window.localStorage.setItem(KEY, JSON.stringify({ structuredHistoryWindow: "junk" }));
    expect(getWebSettingsSnapshot().structuredHistoryWindow).toBe(150);
  });
});
