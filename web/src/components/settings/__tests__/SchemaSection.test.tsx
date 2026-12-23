// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { NumberField } from "../FormFields";
import { SchemaSection } from "../SchemaSection";
import { SettingsFolds } from "../SettingsFolds";
import { SettingsPageContext } from "../../../lib/settingRow";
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
    <SchemaSection
      title="Block"
      description="Its note."
      section={schema[0]!.section}
      schema={schema}
      values={values}
      onSaveField={onSaveField}
      {...extra}
    />,
    { wrapper: SettingsFolds },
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
    const folded = () => container.ownerDocument.querySelector('[data-settings-field="sandbox.extra_volumes"]');
    expect(folded()).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Show 1 more setting Extra volumes" }));
    expect(folded()).toBeTruthy();
  });

  it("puts every block's folded rows in one Advanced section, in page order, each with its own tags", () => {
    const row = (section: string, field: string, over = {}) =>
      descriptor({ section, field, label: field, widget: { kind: "toggle" }, ...over });
    // Each heading carries the tag its folded row needs, so a folded row that took its heading's would lose it.
    const schema = [
      row("a", "a_open", { profile_overridable: false }),
      row("a", "a_late", { advanced: true, profile_overridable: false }),
      row("b", "b_open", { restart: true }),
      row("b", "b_folded", { advanced: true, restart: true }),
    ];
    const block = (section: string) => (
      <SchemaSection
        title={section}
        description=""
        section={section}
        schema={schema}
        values={{}}
        onSaveField={() => true}
      />
    );
    // Block a mounts after b, as a section that waits on /api/about does, but sits above it.
    const page = (withA: boolean) => (
      <SettingsPageContext.Provider value={{ profilePage: true, allWeb: false }}>
        <SettingsFolds>
          {withA && block("a")}
          {block("b")}
        </SettingsFolds>
      </SettingsPageContext.Provider>
    );
    const { rerender } = render(page(false));
    rerender(page(true));
    fireEvent.click(screen.getByRole("button", { name: "Show 2 more settings" }));
    const folded = screen.getByTestId("settings-fold-advanced").querySelectorAll("[data-settings-field]");
    expect(
      [...folded].map((el) => [el.getAttribute("data-settings-field"), el.textContent?.includes("Needs restart")]),
    ).toEqual([
      ["a.a_late", false],
      ["b.b_folded", true],
    ]);
    expect(folded[0]!.textContent).toContain("Same for every Profile");
  });

  it.each([
    ["one terminal app row stays open with its tag", 1, false],
    ["two fold into the Terminal app section", 2, true],
  ])("%s", (_name, count, folded) => {
    const rows = Array.from({ length: count }, (_, i) =>
      descriptor({ field: `tui_${i}`, label: `Terminal row ${i}`, widget: { kind: "toggle" }, tui_only: true }),
    );
    mount([SCHEMA[0]!, ...rows]);
    expect(screen.queryByText("Terminal row 0") === null).toBe(folded);
    expect(screen.queryByRole("button", { name: "Show terminal app settings" }) !== null).toBe(folded);
  });

  it("keeps a fold's button in place, with focus, and closes the fold again", () => {
    mount(SCHEMA);
    const button = screen.getByRole("button", { name: /^Show 1 more setting/ });
    button.focus();
    fireEvent.click(button); // what Enter or Space does on a focused button
    expect(button.getAttribute("aria-expanded")).toBe("true");
    expect(button.textContent).toBe("Show fewer settings");
    expect(document.activeElement).toBe(button);
    expect(document.querySelector('[data-settings-field="sandbox.extra_volumes"]')).not.toBeNull();
    fireEvent.click(button);
    expect(button.getAttribute("aria-expanded")).toBe("false");
    expect(document.querySelector('[data-settings-field="sandbox.extra_volumes"]')).toBeNull();
  });

  it("scrolls to a linked setting once its rows load", async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    const block = (loaded: boolean) => (
      <SettingsFolds>
        <SchemaSection
          title="Block"
          description=""
          section="sandbox"
          schema={SCHEMA}
          values={{}}
          onSaveField={() => true}
          loaded={loaded}
          focusRequest={{ section: "sandbox", field: "enabled_by_default", nonce: 1 }}
        />
      </SettingsFolds>
    );
    const { rerender } = render(block(false));
    rerender(block(true));
    await waitFor(() => expect(scroll).toHaveBeenCalled());
  });

  it("leaves Same for every Profile off a heading whose open terminal app row can differ by Profile", () => {
    const schema = [
      descriptor({ field: "web", label: "Web row", widget: { kind: "toggle" }, profile_overridable: false }),
      descriptor({ field: "tui", label: "Terminal row", widget: { kind: "toggle" }, tui_only: true }),
    ];
    render(
      <SettingsPageContext.Provider value={{ profilePage: true, allWeb: false }}>
        <SettingsFolds>
          <SchemaSection
            title="Block"
            description=""
            section="sandbox"
            schema={schema}
            values={{}}
            onSaveField={() => true}
          />
        </SettingsFolds>
      </SettingsPageContext.Provider>,
    );
    expect(document.getElementById("settings-shared-sandbox-Block")).toBeNull();
    // The shared row says it on its own line instead.
    expect(screen.getByText("Web row").closest("[data-settings-field]")!.textContent).toContain(
      "Same for every Profile",
    );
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
      title: "Block",
      description: "",
      section: schema[0]!.section,
      schema,
      onSaveField: () => true,
      notes: { path: (t: string) => `goes to ${t}` },
    };
    const { rerender } = render(<SchemaSection {...props} values={{ path: "a" }} />, { wrapper: SettingsFolds });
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
