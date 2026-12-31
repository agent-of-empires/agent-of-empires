// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SandboxPanel } from "../steps/SandboxPanel";
import { initialData, type WizardData } from "../wizardReducer";

afterEach(cleanup);

function renderPanel(overrides: Partial<WizardData> = {}) {
  const onChange = vi.fn();
  render(<SandboxPanel data={{ ...initialData, sandboxEnabled: true, ...overrides }} onChange={onChange} />);
  return { onChange };
}

describe("SandboxPanel env lists", () => {
  it("edits the host hook list separately from the container list", () => {
    const { onChange } = renderPanel({ extraEnv: ["A=1"], hookEnv: ["H=2"] });
    expect(screen.getByText("Container environment")).toBeTruthy();
    expect(screen.getByText("Host hook environment")).toBeTruthy();
    fireEvent.change(screen.getByDisplayValue("H=2"), { target: { value: "H=3" } });
    expect(onChange).toHaveBeenCalledWith("hookEnv", ["H=3"]);
    expect(onChange).not.toHaveBeenCalledWith("extraEnv", expect.anything());
  });
});
