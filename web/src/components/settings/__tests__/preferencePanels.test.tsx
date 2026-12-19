// @vitest-environment jsdom

import { beforeEach, describe, expect, it } from "vitest";
import { fireEvent, render } from "@testing-library/react";
import { PanelsSettings } from "../PanelsSettings";

function readStored(): Record<string, unknown> {
  const raw = window.localStorage.getItem("aoe-web-settings");
  return raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
}

const boxes = (container: HTMLElement) =>
  Array.from(container.querySelectorAll("input[type=checkbox]")) as HTMLInputElement[];

beforeEach(() => {
  window.localStorage.clear();
});

describe("PanelsSettings localStorage contract", () => {
  it("file editing defaults off and writes its own key", () => {
    const { container } = render(<PanelsSettings />);
    const [, editing] = boxes(container);
    expect(boxes(container)).toHaveLength(2);
    expect(editing!.checked).toBe(false);
    fireEvent.click(editing!);
    expect(readStored().fileEditing).toBe(true);
    fireEvent.click(editing!);
    expect(readStored().fileEditing).toBe(false);
  });
});
