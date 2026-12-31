// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { AcpDefaultsWidget } from "../AcpDefaultsWidget";
import * as api from "../../../lib/api";

const ROW = { labelId: "row-label", controlId: "row-control" };

// FormFields' SelectField/TextField render the label as a sibling, not
// associated by id, so findByLabelText misses them; locate the control by its
// label's container instead (the same pattern the session-tab test uses).
async function controlByLabel<T extends Element>(label: string, tag: string): Promise<T> {
  const labelEl = await screen.findByText(label);
  const control = labelEl.parentElement?.querySelector(tag);
  expect(control).toBeTruthy();
  return control as T;
}

vi.mock("../../../lib/api", () => ({
  fetchAgents: vi.fn(),
  fetchAcpOptionCatalog: vi.fn(),
}));

const DESCRIPTOR = {
  section: "session",
  field: "acp_defaults",
  category: "Session",
  label: "Structured View Defaults",
  description: "",
  widget: { kind: "custom" as const, id: "acp-defaults" },
  web_write: { policy: "allow" as const },
  profile_overridable: true,
  validation: { rule: "none" as const },
  advanced: false,
};

function agent(name: string, acp_capable = true) {
  return {
    kind: "builtin",
    name,
    binary: name,
    host_only: false,
    installed: true,
    install_hint: "",
    oneshot_capable: false,
    acp_capable,
    acp_installed: acp_capable,
  };
}

function catalog(agents: Record<string, unknown>) {
  return { version: 1, agents };
}

const OPENCODE_ENTRY = {
  updated_at: "2026-07-03T00:00:00Z",
  options: [
    {
      id: "model",
      name: "Model",
      category: "model",
      current_value: "",
      options: [
        { value: "openai/gpt-5.5", name: "GPT-5.5" },
        { value: "anthropic/opus", name: "Opus" },
      ],
    },
    {
      id: "mode",
      name: "Mode",
      category: "mode",
      current_value: "",
      options: [
        { value: "default", name: "Default" },
        { value: "plan", name: "Plan" },
      ],
    },
    {
      id: "thought_level",
      name: "Thinking",
      category: "thought_level",
      current_value: "",
      options: [
        { value: "low", name: "Low" },
        { value: "high", name: "High" },
      ],
    },
  ],
};

beforeEach(() => {
  vi.mocked(api.fetchAgents).mockResolvedValue([agent("opencode")] as never);
  vi.mocked(api.fetchAcpOptionCatalog).mockResolvedValue(catalog({ opencode: OPENCODE_ENTRY }) as never);
});

it("renders a model dropdown from the catalog, saves the selection, and prunes a cleared agent", async () => {
  const save = vi.fn();
  render(
    <AcpDefaultsWidget
      descriptor={DESCRIPTOR}
      row={ROW}
      value={{ opencode: { model: "openai/gpt-5.5" } }}
      save={save}
    />,
  );
  const select = await controlByLabel<HTMLSelectElement>("Default model", "select");
  // Connector default + two advertised models.
  expect(Array.from(select.options).map((o) => o.value)).toEqual(["", "openai/gpt-5.5", "anthropic/opus"]);
  fireEvent.change(select, { target: { value: "anthropic/opus" } });
  expect(save).toHaveBeenCalledWith({ opencode: { model: "anthropic/opus" } });
  fireEvent.change(select, { target: { value: "" } });
  expect(save).toHaveBeenLastCalledWith({});
});

it.each([
  ["Default mode", "mode", "plan"],
  ["Default thinking", "effort", "high"],
] as const)("saves %s without replacing sibling defaults", async (label, key, selection) => {
  const save = vi.fn();
  const defaults = {
    model: "openai/gpt-5.5",
    mode: "default",
    effort: "low",
    effort_by_model: { "anthropic/opus": "high" },
  };
  const sibling = { model: "other-model", mode: "other-mode" };
  render(
    <AcpDefaultsWidget descriptor={DESCRIPTOR} row={ROW} value={{ opencode: defaults, other: sibling }} save={save} />,
  );
  fireEvent.change(await controlByLabel<HTMLSelectElement>(label, "select"), { target: { value: selection } });
  expect(save).toHaveBeenCalledWith({ opencode: { ...defaults, [key]: selection }, other: sibling });
});

it("removes one per-model override without discarding other overrides or defaults", async () => {
  const save = vi.fn();
  const defaults = {
    model: "openai/gpt-5.5",
    mode: "plan",
    effort: "low",
    effort_by_model: { "openai/gpt-5.5": "high", "anthropic/opus": "low" },
  };
  const sibling = { effort_by_model: { "other-model": "high" } };
  render(
    <AcpDefaultsWidget descriptor={DESCRIPTOR} row={ROW} value={{ opencode: defaults, other: sibling }} save={save} />,
  );
  fireEvent.click(await screen.findByRole("button", { name: "Remove override for openai/gpt-5.5" }));
  expect(save).toHaveBeenCalledWith({
    opencode: { ...defaults, effort_by_model: { "anthropic/opus": "low" } },
    other: sibling,
  });
});

it("adds a per-model thinking override from catalog models", async () => {
  const save = vi.fn();
  render(<AcpDefaultsWidget descriptor={DESCRIPTOR} row={ROW} value={{}} save={save} />);
  const adder = (await screen.findByLabelText("Add per-model thinking override for opencode")) as HTMLSelectElement;
  fireEvent.change(adder, { target: { value: "openai/gpt-5.5" } });
  // Defaults to the first advertised thinking level.
  expect(save).toHaveBeenCalledWith({
    opencode: { effort_by_model: { "openai/gpt-5.5": "low" } },
  });
});
