// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import {
  DefaultToolWidget,
  LoggingTargetsWidget,
  SmartRenameModelWidget,
  ThemeNameWidget,
  type CustomWidgetProps,
} from "../customWidgets";

const ROW = { labelId: "row-label", controlId: "row-control" };

const fetchThemes = vi.fn(() =>
  Promise.resolve([
    { name: "dark", label: "Dark" },
    { name: "light", label: "Light" },
  ]),
);
const dispatchThemePickerChanged = vi.fn();
const agent = (name: string, installed: boolean, oneshot_capable: boolean) => ({
  name,
  kind: "builtin" as const,
  binary: name,
  host_only: false,
  installed,
  install_hint: "",
  oneshot_capable,
  acp_capable: true,
  acp_installed: true,
  acp_args: [],
});
const fetchAgents = vi.fn(() =>
  Promise.resolve([
    agent("claude", true, true),
    agent("codex", true, true),
    agent("gemini", false, true),
    agent("cursor", true, false),
  ]),
);

vi.mock("../../../lib/api", () => ({
  fetchThemes: () => fetchThemes(),
  fetchAgents: () => fetchAgents(),
  fetchResolvedTheme: () => Promise.resolve(null),
}));
vi.mock("../../../hooks/useResolvedTheme", () => ({
  dispatchThemePickerChanged: (t?: string) => dispatchThemePickerChanged(t),
  useCurrentTheme: () => null,
}));

beforeEach(() => {
  vi.clearAllMocks();
});

function mount(Widget: (p: CustomWidgetProps) => React.ReactElement, label: string, value: unknown) {
  const save = vi.fn(() => Promise.resolve(true));
  const descriptor = {
    section: "x",
    field: "f",
    category: "X",
    label,
    description: "",
    widget: { kind: "custom", id: "f" },
    web_write: { policy: "allow" },
    profile_overridable: true,
    validation: { rule: "none" },
    advanced: false,
  } as SettingsFieldDescriptor;
  // The row draws the label the widget's control is named by.
  const view = (v: unknown) => (
    <>
      <span id={ROW.labelId}>{label}</span>
      <Widget descriptor={descriptor} row={ROW} value={v} save={save} />
    </>
  );
  const utils = render(view(value));
  const rerender = (next: unknown) => utils.rerender(view(next));
  return { save, rerender, container: utils.container };
}

const control = (label: string, tag: "select" | "input") =>
  Array.from(document.querySelectorAll("label"))
    .find((l) => l.textContent === label)
    ?.parentElement?.querySelector(tag) as HTMLSelectElement & HTMLInputElement;

function commitText(input: HTMLInputElement, value: string) {
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value } });
  fireEvent.blur(input);
}

it("LoggingTargetsWidget clears one area without losing unrelated overrides", () => {
  const initial = { "runtime.ws": "warn", "plugin:external": "error" };
  const { save, rerender } = mount(LoggingTargetsWidget, "Targets", initial);
  fireEvent.change(control("server.lifecycle", "select"), { target: { value: "debug" } });
  expect(save).toHaveBeenLastCalledWith({ ...initial, "server.lifecycle": "debug" });
  rerender({ ...initial, "server.lifecycle": "debug" });
  fireEvent.change(control("migrations.v043", "select"), { target: { value: "info" } });
  expect(save).toHaveBeenLastCalledWith({ ...initial, "server.lifecycle": "debug", "migrations.v043": "info" });
  rerender({ ...initial, "server.lifecycle": "debug", "migrations.v043": "info" });
  fireEvent.change(control("migrations.v043", "select"), { target: { value: "" } });
  expect(save).toHaveBeenLastCalledWith({ ...initial, "server.lifecycle": "debug" });
});

describe("ThemeNameWidget", () => {
  it("repaints only for a pick whose save succeeds", async () => {
    const { save } = mount(ThemeNameWidget, "Theme", "");
    save.mockResolvedValueOnce(false);
    // Swatches show labels and save names.
    fireEvent.click(await screen.findByRole("radio", { name: "Light" }));
    fireEvent.click(screen.getByRole("radio", { name: "Dark" }));
    expect(save.mock.calls).toEqual([["light"], ["dark"]]);
    // Both saves settle in pick order, so the rejected pick has had its turn once the accepted one repaints.
    await waitFor(() => expect(dispatchThemePickerChanged).toHaveBeenCalledWith("dark"));
    expect(dispatchThemePickerChanged.mock.calls).toEqual([["dark"]]);
  });
});

it("SmartRenameModelWidget rows cover installed one-shot agents; edits set or remove only that key", async () => {
  const { save } = mount(SmartRenameModelWidget, "Model", { codex: "gpt-5" });
  await waitFor(() => expect(control("codex", "input")).toBeTruthy());
  expect(control("gemini", "input")).toBeFalsy();
  expect(control("cursor", "input")).toBeFalsy();
  commitText(control("claude", "input"), "haiku");
  expect(save).toHaveBeenCalledWith({ codex: "gpt-5", claude: "haiku" });
  commitText(control("codex", "input"), "");
  expect(save).toHaveBeenLastCalledWith({});
});

it("DefaultToolWidget clears to null when emptied", () => {
  const { save, container } = mount(DefaultToolWidget, "Default agent", "claude");
  commitText(container.querySelector<HTMLInputElement>('input[type="text"]')!, "");
  expect(save).toHaveBeenCalledWith(null);
});
