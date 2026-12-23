// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { NumberField } from "../FormFields";
import { SchemaSection } from "../SchemaSection";
import type { SettingsFieldDescriptor } from "../../../lib/types";

function descriptor(
  over: Partial<SettingsFieldDescriptor> & Pick<SettingsFieldDescriptor, "field" | "label" | "widget">,
): SettingsFieldDescriptor {
  return {
    section: "sandbox",
    category: "Sandbox",
    description: "",
    web_write: { policy: "allow" },
    profile_overridable: true,
    validation: { rule: "none" },
    advanced: false,
    ...over,
  };
}

const SCHEMA: SettingsFieldDescriptor[] = [
  descriptor({ field: "enabled_by_default", label: "Sandbox enabled by default", widget: { kind: "toggle" } }),
  descriptor({
    field: "default_terminal_mode",
    label: "Default terminal mode",
    widget: {
      kind: "select",
      options: [
        { value: "host", label: "Host" },
        { value: "container", label: "Container" },
      ],
    },
  }),
  descriptor({
    field: "extra_volumes",
    label: "Extra volumes",
    widget: { kind: "list" },
    validation: { rule: "volume_list" },
    advanced: true,
  }),
  descriptor({
    field: "node_path",
    label: "Node path",
    widget: { kind: "text" },
    web_write: { policy: "local_only", reason: "host binary" },
  }),
  descriptor({ section: "worktree", field: "enabled", label: "Worktrees enabled", widget: { kind: "toggle" } }),
];

function mount(schema: SettingsFieldDescriptor[], values: Record<string, unknown> = {}, extra = {}) {
  const onSaveField = vi.fn(() => true);
  const { container } = render(
    <SchemaSection section={schema[0]!.section} schema={schema} values={values} onSaveField={onSaveField} {...extra} />,
  );
  return { onSaveField, container };
}

describe("SchemaSection", () => {
  it("renders this section's web-writable fields, folds advanced ones, and emits (section, field, value)", () => {
    const { onSaveField, container } = mount(SCHEMA, { enabled_by_default: false, default_terminal_mode: "host" });
    expect(screen.queryByText("Node path")).toBeNull();
    expect(screen.queryByText("Worktrees enabled")).toBeNull();
    fireEvent.click(container.querySelector("button[role=switch]")!);
    expect(onSaveField).toHaveBeenCalledWith("sandbox", "enabled_by_default", true);
    fireEvent.change(container.querySelector("select")!, { target: { value: "container" } });
    expect(onSaveField).toHaveBeenCalledWith("sandbox", "default_terminal_mode", "container");
    expect(screen.queryByText("Extra volumes")).toBeNull();
    fireEvent.click(screen.getByText("Advanced"));
    expect(screen.getByText("Extra volumes")).toBeTruthy();
  });

  it.each([
    ["text", "old", ["first", "second", "third"], ["first", "second", "third"]],
    ["number", 1, ["2", "3", "4"], [2, 3, 4]],
  ] as const)(
    "keeps typing in a %s field after Enter, and saves it on the next Enter or on blur",
    (kind, saved, typed, sent) => {
      const { container, onSaveField } = mount([descriptor({ field: "image", label: "Image", widget: { kind } })], {
        image: saved,
      });
      const input = container.querySelector("input")!;
      fireEvent.focus(input);
      typed.forEach((value, i) => {
        fireEvent.change(input, { target: { value } });
        expect(input.value).toBe(value);
        if (i < typed.length - 1) fireEvent.keyDown(input, { key: "Enter" });
        else fireEvent.blur(input);
      });
      expect(onSaveField.mock.calls).toEqual(sent.map((value) => ["sandbox", "image", value]));
    },
  );

  it("an untouched focused number follows a newer value and blurs without saving", () => {
    const onChange = vi.fn();
    const { rerender } = render(<NumberField label="Limit" value={5} onChange={onChange} />);
    const input = screen.getByRole<HTMLInputElement>("spinbutton");
    fireEvent.focus(input);
    rerender(<NumberField label="Limit" value={10} onChange={onChange} />);
    expect(input.value).toBe("10");
    fireEvent.blur(input);
    expect(onChange).not.toHaveBeenCalled();
  });

  // The value prop stays 5, so the box shows 5 again after any commit; only the cleared case checks it.
  it.each([
    ["a cleared number reverts to its saved value", "", [], "5"],
    ["a typed 0 saves", "0", [[0]], undefined],
  ])("%s", (_name, typed, calls, shown) => {
    const onChange = vi.fn();
    render(<NumberField label="Limit" value={5} onChange={onChange} />);
    const input = screen.getByRole<HTMLInputElement>("spinbutton");
    fireEvent.change(input, { target: { value: typed } });
    fireEvent.blur(input);
    expect(onChange.mock.calls).toEqual(calls);
    if (shown !== undefined) expect(input.value).toBe(shown);
  });

  it("an untouched focused text field's note follows a newer saved value", () => {
    const schema = [descriptor({ field: "path", label: "Path", widget: { kind: "text" } })];
    const props = {
      section: schema[0]!.section,
      schema,
      onSaveField: () => true,
      notes: { path: (t: string) => `goes to ${t}` },
    };
    const { rerender } = render(<SchemaSection {...props} values={{ path: "a" }} />);
    const input = screen.getByRole("textbox");
    fireEvent.focus(input);
    rerender(<SchemaSection {...props} values={{ path: "b" }} />);
    fireEvent.blur(input);
    expect(screen.getByText("goes to b")).toBeTruthy();
  });

  it("validates env_list entries before saving", () => {
    const { onSaveField } = mount(
      [descriptor({ field: "environment", label: "Env", widget: { kind: "list" }, validation: { rule: "env_list" } })],
      { environment: [] },
    );
    fireEvent.click(screen.getByText("+ Add"));
    const input = screen.getByRole("textbox");
    for (const value of ["1bad", "FOO=bar"]) {
      fireEvent.change(input, { target: { value } });
      fireEvent.keyDown(input, { key: "Enter" });
    }
    expect(onSaveField).toHaveBeenCalledTimes(1);
    expect(onSaveField).toHaveBeenCalledWith("sandbox", "environment", ["FOO=bar"]);
  });
});
