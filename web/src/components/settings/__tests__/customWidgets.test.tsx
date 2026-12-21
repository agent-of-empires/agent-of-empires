// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import {
  DefaultToolWidget,
  LoggingTargetsWidget,
  SmartRenameModelWidget,
  SpeechVoiceWidget,
  ThemeNameWidget,
  WebThemeWidget,
  type CustomWidgetProps,
} from "../customWidgets";

const ROW = { labelId: "row-label", controlId: "row-control" };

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
  fetchAgents: () => fetchAgents(),
  fetchThemes: () => Promise.resolve(["zinc", "light"].map((name) => ({ name, label: name }))),
  fetchResolvedTheme: () => Promise.resolve(null),
}));
const repaint = vi.hoisted(() => vi.fn());
const painted = vi.hoisted(() => ({ theme: null as { name: string } | null }));
vi.mock("../../../hooks/useResolvedTheme", () => ({
  dispatchThemePickerChanged: repaint,
  useCurrentTheme: () => painted.theme,
}));

beforeEach(() => {
  vi.clearAllMocks();
  painted.theme = { name: "zinc" };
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

it("a web theme starts from the painted one, is picked under its switch, and turns off by clearing", async () => {
  const { save, rerender, container } = mount(WebThemeWidget, "Use a different theme on the web", "");
  const page = within(container);
  const toggle = () => page.getByRole("switch", { name: "Use a different theme on the web" });
  expect(page.queryByRole("radiogroup")).toBeNull();
  fireEvent.click(toggle());
  expect(save).toHaveBeenLastCalledWith("zinc");
  rerender("zinc");
  expect(page.getByRole("radiogroup", { name: "Web theme" })).toBeTruthy();
  fireEvent.click(await page.findByRole("radio", { name: "light" }));
  expect(save).toHaveBeenLastCalledWith("light");
  rerender("light");
  fireEvent.click(toggle());
  expect(save).toHaveBeenLastCalledWith("");
  await waitFor(() => expect(repaint).toHaveBeenCalledTimes(3));
});

it("an unset terminal theme shows the default as checked, not the web's own theme", async () => {
  painted.theme = { name: "light" };
  mount(ThemeNameWidget, "Theme", "");
  expect((await screen.findByRole("radio", { name: "zinc" })).getAttribute("aria-checked")).toBe("true");
  expect(screen.getByRole("radio", { name: "light" }).getAttribute("aria-checked")).toBe("false");
});

it("SpeechVoiceWidget lists the browser's voices and saves the chosen name", () => {
  const synth = {
    getVoices: () => [
      { name: "Samantha", lang: "en-US" },
      { name: "Thomas", lang: "fr-FR" },
    ],
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  };
  Object.defineProperty(window, "speechSynthesis", { value: synth, configurable: true });
  try {
    const { save, container } = mount(SpeechVoiceWidget, "Voice mode voice", "");
    const select = container.querySelector("select")!;
    expect(Array.from(select.options).map((o) => o.value)).toEqual(["", "Samantha", "Thomas"]);
    fireEvent.change(select, { target: { value: "Thomas" } });
    expect(save).toHaveBeenLastCalledWith("Thomas");
  } finally {
    delete (window as unknown as { speechSynthesis?: unknown }).speechSynthesis;
  }
});

it("SpeechVoiceWidget keeps a saved voice this browser does not have", () => {
  Object.defineProperty(window, "speechSynthesis", { value: { getVoices: () => [] }, configurable: true });
  try {
    const { container } = mount(SpeechVoiceWidget, "Voice mode voice", "Nova");
    const select = container.querySelector("select")!;
    expect(Array.from(select.options).map((o) => o.value)).toEqual(["", "Nova"]);
    expect(select.options[1]?.label).toContain("not available");
  } finally {
    delete (window as unknown as { speechSynthesis?: unknown }).speechSynthesis;
  }
});

it("the web theme's switch waits for the painted theme it starts from, but can always be turned off", () => {
  painted.theme = null;
  const { save, rerender } = mount(WebThemeWidget, "Use a different theme on the web", "");
  fireEvent.click(screen.getByRole("switch"));
  expect(save).not.toHaveBeenCalled();
  rerender("light");
  fireEvent.click(screen.getByRole("switch"));
  expect(save).toHaveBeenLastCalledWith("");
});
