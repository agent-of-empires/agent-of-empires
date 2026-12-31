// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { AgentPanel } from "../steps/AgentPanel";
import { AgentPickerEssentials } from "../steps/AgentPickerEssentials";
import { initialData, type WizardData } from "../wizardReducer";
import type { AgentInfo } from "../../../lib/types";
import { agent } from "./fixtures";

afterEach(cleanup);

const claude = agent("claude");
const custom = agent("remote-helper", {
  kind: "custom",
  acp_capable: false,
  install_hint: "Configured custom agent",
});
const acpCustom = agent("oc-superpowers", { kind: "custom" });
const aider = agent("aider", { acp_capable: false });

function renderPanel(data: Partial<WizardData> = {}) {
  const onChange = vi.fn();
  render(
    <AgentPanel data={{ ...initialData, ...data }} onChange={onChange} agents={[claude, custom, acpCustom, aider]} />,
  );
  return { onChange };
}

describe("AgentPickerEssentials", () => {
  const renderPicker = (tool: string, agents: AgentInfo[]) => {
    const onChange = vi.fn();
    render(<AgentPickerEssentials data={{ ...initialData, tool }} onChange={onChange} agents={agents} />);
    return { onChange };
  };

  it("lists installed built-ins, configured custom agents, and plugin-provided agents", () => {
    const plugin = agent("plugin-agent", {
      kind: "plugin",
      install_hint: "Provided by AoE plugin",
    });
    const { onChange } = renderPicker("claude", [claude, custom, plugin, agent("uninstalled", { installed: false })]);
    expect(screen.queryByRole("button", { name: "uninstalled", exact: true })).toBeNull();
    expect(screen.getAllByText("Custom").length).toBeGreaterThan(0);
    fireEvent.click(screen.getByRole("button", { name: /remote-helper/ }));
    expect(onChange).toHaveBeenCalledWith("tool", "remote-helper");
    fireEvent.click(screen.getByRole("button", { name: /plugin-agent/ }));
    expect(onChange).toHaveBeenCalledWith("tool", "plugin-agent");
  });
});

describe("AgentPanel launch fields", () => {
  it("edits the instructions, args and override", () => {
    const { onChange } = renderPanel();
    fireEvent.change(screen.getByLabelText("Agent instructions"), {
      target: { value: "be terse" },
    });
    // Found by their visible labels, which proves the label is tied to the input.
    fireEvent.change(screen.getByLabelText("Additional arguments"), { target: { value: "--x" } });
    fireEvent.change(screen.getByLabelText("Command override"), { target: { value: "cc" } });
    expect(onChange.mock.calls).toEqual([
      ["customInstruction", "be terse"],
      ["extraArgs", "--x"],
      ["commandOverride", "cc"],
    ]);
  });
});
