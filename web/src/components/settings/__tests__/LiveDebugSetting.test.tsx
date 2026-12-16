// @vitest-environment jsdom

import { fireEvent, render, screen } from "@testing-library/react";
import { useRef } from "react";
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

  it("traces no input typed while it is off, also after it is back on", async () => {
    const toggle = await load();
    const [{ InputTraceOverlay }, { bindHiddenInput, resetHiddenInput }, { useLiveDebug }] = await Promise.all([
      import("../../live-terminal/InputTraceOverlay"),
      import("../../../lib/mobileKeyboardProxy"),
      import("../../../lib/liveDebug"),
    ]);
    function Terminal() {
      const inputRef = useRef<HTMLTextAreaElement>(null);
      return (
        <>
          <textarea ref={inputRef} aria-label="terminal" />
          {useLiveDebug() && <InputTraceOverlay inputRef={inputRef} active />}
        </>
      );
    }
    render(<Terminal />);
    const input = screen.getByLabelText<HTMLTextAreaElement>("terminal");
    bindHiddenInput(input, () => true, "live");
    const type = (text: string) => fireEvent.input(input, { target: { value: input.value + text } });
    const trace = () => document.querySelector("[data-input-trace]")?.textContent;

    fireEvent.click(toggle);
    type("before");
    expect(trace()).toContain('SEND del=0 "before"');

    fireEvent.click(toggle);
    expect(trace()).toBeUndefined();
    type("secret");

    fireEvent.click(toggle);
    expect(trace()).not.toContain("secret");
    type("after");
    expect(trace()).toContain('SEND del=0 "after"');
    expect(trace()).not.toContain("secret");

    // Once the input is reset, as Enter does, its value is traced again.
    resetHiddenInput(input);
    fireEvent.keyDown(input, { key: "n" });
    type("next");
    expect(trace()).toContain('v="\\n\\n\\nnext"');
    expect(trace()).not.toContain("secret");
  });
});
