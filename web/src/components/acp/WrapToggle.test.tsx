// @vitest-environment jsdom
//
// Per-block line wrap: blocks start from `acp.wrap_tool_output`, each block
// toggles on its own, and wrapped output is one element per source line.

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark-plus", appearance: "dark" }),
}));

import { AcpPrefsProvider, type AcpPrefs } from "../../lib/acpPrefs";
import { RawBlock } from "./ToolCardChrome";

afterEach(cleanup);

function prefs(wrapToolOutput: boolean): AcpPrefs {
  return {
    showToolDurations: true,
    wrapToolOutput,
    replayEvents: 0,
    compactionReminder: false,
    compactionReminderPercent: 75,
  };
}

function renderWith(wrapToolOutput: boolean, ui: React.ReactNode) {
  return render(<AcpPrefsProvider value={prefs(wrapToolOutput)}>{ui}</AcpPrefsProvider>);
}

describe("RawBlock wrap toggle", () => {
  it("scrolls by default and wraps per line after a tap", () => {
    const { container } = renderWith(false, <RawBlock label="output" text={"first\nsecond"} />);
    const toggle = screen.getByRole("button", { name: /wrap/i });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(container.querySelector(".wrap-lines")).toBeNull();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    const lines = container.querySelectorAll(".wrap-lines .wrap-line");
    expect([...lines].map((l) => l.textContent)).toEqual(["first", "second"]);

    fireEvent.click(toggle);
    expect(container.querySelector(".wrap-lines")).toBeNull();
  });
});
