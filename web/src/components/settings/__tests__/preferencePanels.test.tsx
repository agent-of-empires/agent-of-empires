// @vitest-environment jsdom

import type { ReactElement } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { TerminalSettings } from "../../TerminalSettings";
import { DiffSettings } from "../DiffSettings";
import { MobileKeysSettings } from "../MobileKeysSettings";
import { PanelsSettings } from "../PanelsSettings";
import { StructuredViewDisplaySettings } from "../StructuredViewDisplaySettings";

function readStored(): Record<string, unknown> {
  const raw = window.localStorage.getItem("aoe-web-settings");
  return raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
}

const switches = (container: HTMLElement) => Array.from(container.querySelectorAll("[role=switch]"));

beforeEach(() => {
  window.localStorage.clear();
});
afterEach(cleanup);

describe("preference panels", () => {
  it.each<[string, ReactElement]>([
    ["Layout", <PanelsSettings />],
    ["Diff", <DiffSettings />],
    ["Web terminal", <TerminalSettings />],
    ["Mobile keys", <MobileKeysSettings />],
    ["Structured view", <StructuredViewDisplaySettings />],
  ])("%s puts every switch and number in a shared row, with no checkbox", (_, panel) => {
    // Both keep-alive limits show only while their switch is on.
    window.localStorage.setItem(
      "aoe-web-settings",
      JSON.stringify({ persistentTerminals: true, persistentStructuredViews: true }),
    );
    const { container } = render(panel);
    expect(container.querySelector("input[type=checkbox]")).toBeNull();
    const controls = Array.from(container.querySelectorAll("[role=switch], input[type=number]"));
    expect(controls.length).toBeGreaterThan(0);
    // A row names its control by id; a control drawn outside one names itself.
    for (const control of controls) {
      expect(document.getElementById(control.getAttribute("aria-labelledby") ?? ""), control.outerHTML).not.toBeNull();
    }
  });
});

describe("PanelsSettings localStorage contract", () => {
  it("file editing defaults off and writes its own key", () => {
    const { container } = render(<PanelsSettings />);
    const [editing] = switches(container);
    expect(switches(container)).toHaveLength(1);
    expect(editing!.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(editing!);
    expect(readStored().fileEditing).toBe(true);
    fireEvent.click(editing!);
    expect(readStored().fileEditing).toBe(false);
  });
});
