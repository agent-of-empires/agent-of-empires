// @vitest-environment jsdom

import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const KEY = "aoe-live-debug";

/** A fresh module, so its saved choice is read from this test's storage. */
async function load() {
  vi.resetModules();
  const [{ LiveDebugSetting }, { useLiveDebug }] = await Promise.all([
    import("../LiveDebugSetting"),
    import("../../../lib/liveDebug"),
  ]);
  function Overlay() {
    return useLiveDebug() ? <p>overlay</p> : null;
  }
  render(
    <>
      <LiveDebugSetting />
      <Overlay />
    </>,
  );
  return screen.getByRole("switch", { name: "Terminal debug overlay" });
}

beforeEach(() => localStorage.clear());

describe("LiveDebugSetting", () => {
  it("turns the overlay on and off for this device, without a reload", async () => {
    const toggle = await load();
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    expect(screen.queryByText("overlay")).toBeNull();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    expect(screen.getByText("overlay")).toBeTruthy();
    expect(localStorage.getItem(KEY)).toBe("true");

    fireEvent.click(toggle);
    expect(screen.queryByText("overlay")).toBeNull();
    expect(localStorage.getItem(KEY)).toBeNull();
  });

  it("reads the saved choice on load", async () => {
    localStorage.setItem(KEY, "true");
    const toggle = await load();
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    expect(screen.getByText("overlay")).toBeTruthy();
  });
});
