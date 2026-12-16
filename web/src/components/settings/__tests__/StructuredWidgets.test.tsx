// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { useState } from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ListField } from "../FormFields";
import { SchemaSection } from "../SchemaSection";
import type { SettingsFieldDescriptor, SettingsObjectField } from "../../../lib/types";

const SECTION = "plugin:acme.cron";

const fetchMock = vi.fn();
beforeEach(() => {
  fetchMock.mockReset();
  fetchMock.mockResolvedValue({
    ok: true,
    json: async () => ({
      options: [
        { value: "claude-code", label: "Claude Code" },
        { value: "codex", label: "Codex" },
      ],
    }),
  });
  vi.stubGlobal("fetch", fetchMock);
});

function descriptor(field: string, widget: SettingsFieldDescriptor["widget"]): SettingsFieldDescriptor {
  return {
    section: SECTION,
    field,
    category: "Plugins",
    label: field,
    description: "",
    web_write: { policy: "allow" },
    profile_overridable: false,
    validation: { rule: "none" },
    advanced: false,
    widget,
  } as SettingsFieldDescriptor;
}

const itemField = (field: string, widget: SettingsObjectField["widget"], required = false) =>
  ({ field, label: field, required, widget, validation: { rule: "str" } }) as SettingsObjectField;
const jobs = (...fields: SettingsObjectField[]) => [
  descriptor("jobs", { kind: "object_list", id_field: "id", fields }),
];

const CRON_JOBS = jobs(
  itemField("agent", { kind: "dynamic_select", source: "acp_agents" }, true),
  itemField("schedule", { kind: "cron" }, true),
);
const MULTI_JOBS = jobs(itemField("projects", { kind: "dynamic_multi_select", source: "projects" }));

function renderSection(schema: SettingsFieldDescriptor[], values: Record<string, unknown>) {
  const onSave = vi.fn().mockResolvedValue(true);
  const utils = render(<SchemaSection section={SECTION} schema={schema} values={values} onSaveField={onSave} />);
  const lastValue = async () => {
    await waitFor(() => expect(onSave).toHaveBeenCalled());
    return onSave.mock.calls.at(-1)![2];
  };
  return { onSave, lastValue, ...utils };
}

const job = (id: string, agent = "codex", schedule = "0 9 * * 1-5") => ({ id, agent, schedule });

describe("object_list", () => {
  it("keeps a new item as a local draft until its required fields are filled", async () => {
    const { onSave, lastValue } = renderSection(CRON_JOBS, { jobs: [] });
    fireEvent.click(screen.getByText("Add item"));
    await screen.findByText("Item 1");
    expect(onSave).not.toHaveBeenCalled();

    const cron = screen.getByPlaceholderText("0 9 * * 1-5");
    fireEvent.focus(cron);
    fireEvent.change(cron, { target: { value: "0 9 * * 1-5" } });
    fireEvent.blur(cron);
    await screen.findByText("Claude Code");
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "claude-code" } });

    const value = (await lastValue()) as { id: string }[];
    expect(onSave.mock.calls.at(-1)!.slice(0, 2)).toEqual([SECTION, "jobs"]);
    expect(value).toHaveLength(1);
    expect(typeof value[0]!.id).toBe("string");
  });

  it("removes and reorders items", async () => {
    const removed = renderSection(CRON_JOBS, { jobs: [job("id-1")] });
    fireEvent.click(screen.getByRole("button", { name: "Remove item" }));
    await waitFor(() => expect(removed.onSave).toHaveBeenCalledWith(SECTION, "jobs", []));
    removed.unmount();

    const moved = renderSection(CRON_JOBS, { jobs: [job("id-1"), job("id-2", "claude-code", "0 17 * * 1-5")] });
    fireEvent.click(screen.getAllByRole("button", { name: "Move down" })[0]!);
    expect(((await moved.lastValue()) as { id: string }[]).map((it) => it.id)).toEqual(["id-2", "id-1"]);
  });

  it("re-syncs its working copy when persisted items change externally", async () => {
    const { rerender, onSave } = renderSection(CRON_JOBS, { jobs: [] });
    expect(screen.queryByText("Item 1")).toBeNull();
    rerender(
      <SchemaSection section={SECTION} schema={CRON_JOBS} values={{ jobs: [job("id-1")] }} onSaveField={onSave} />,
    );
    expect(await screen.findByText("Item 1")).toBeTruthy();
  });
});

describe("dynamic_multi_select", () => {
  it.each([
    [[], ["claude-code"]],
    [["claude-code", "ghost"], ["ghost"]],
  ])("toggling Claude Code on %j persists %j, keeping unavailable values", async (projects, expected) => {
    const { lastValue } = renderSection(MULTI_JOBS, { jobs: [{ id: "j1", projects }] });
    await screen.findByText("Claude Code");
    if (projects.includes("ghost")) expect(screen.getByText("ghost (unavailable)")).toBeTruthy();
    fireEvent.click(screen.getByLabelText("Claude Code"));
    expect(((await lastValue()) as { projects: string[] }[])[0]!.projects).toEqual(expected);
  });
});

describe("ListField with a controlled parent", () => {
  function Controlled({ initial, delayed = false }: { initial: string[]; delayed?: boolean }) {
    const [items, setItems] = useState(initial);
    return (
      <ListField
        label="tags"
        items={items}
        onChange={(next) => (delayed ? setTimeout(() => setItems(next), 0) : setItems(next))}
      />
    );
  }
  const rows = () => screen.getAllByTitle(/^Edit /).map((b) => b.getAttribute("title")!.slice(5));

  it.each([
    ["middle", false],
    ["middle, parent updates asynchronously", true],
  ])("keeps editing the same entry after an earlier one is removed (%s)", async (_name, delayed) => {
    render(<Controlled initial={["a", "b", "c"]} delayed={delayed} />);
    fireEvent.click(screen.getByTitle("Edit b"));
    fireEvent.change(screen.getByDisplayValue("b"), { target: { value: "x" } });
    fireEvent.click(screen.getAllByTitle(/^Remove /)[0]!);
    await waitFor(() => expect(rows()).toEqual(["c"]));
    const input = screen.getByDisplayValue("x");
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(rows()).toEqual(["x", "c"]));
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("edits the right one of two identical entries after an earlier removal", async () => {
    render(<Controlled initial={["a", "b", "b"]} />);
    fireEvent.click(screen.getAllByTitle("Edit b")[0]!);
    fireEvent.click(screen.getAllByTitle(/^Remove /)[0]!);
    fireEvent.change(await screen.findByDisplayValue("b"), { target: { value: "x" } });
    fireEvent.click(screen.getByText("Save"));
    await waitFor(() => expect(rows()).toEqual(["x", "b"]));
  });

  it("closes the editor when the parent drops the edited entry", () => {
    const noop = vi.fn();
    const { rerender } = render(<ListField label="tags" items={["a", "b"]} onChange={noop} />);
    fireEvent.click(screen.getByTitle("Edit b"));
    expect(screen.getByRole("textbox")).toBeTruthy();
    rerender(<ListField label="tags" items={["a"]} onChange={noop} />);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.getByText("+ Add")).toBeTruthy();
  });

  it("ignores Enter that confirms an IME composition", () => {
    const onChange = vi.fn();
    render(<ListField label="tags" items={[]} onChange={onChange} />);
    fireEvent.click(screen.getByText("+ Add"));
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "か" } });
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    // Safari reports the composition-ending Enter with isComposing false and keyCode 229.
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(onChange).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith(["か"]);
  });
});
