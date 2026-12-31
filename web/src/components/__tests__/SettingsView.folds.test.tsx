// @vitest-environment jsdom
// Saving settings of the Sandbox and Updates tabs, the Advanced fold included (#1515).

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";

const PROFILES = [{ name: "main", is_default: true }];

const ELEV = { policy: "requires_elevation", reason: "host filesystem" } as const;
type Row = [
  section: string,
  field: string,
  label: string,
  widget: Record<string, unknown>,
  advanced: boolean,
  elevated?: boolean,
  rule?: string,
];

// A representative slice of the real `#[setting(...)]` shapes, labels included.
const ROWS: Row[] = [
  ["sandbox", "enabled_by_default", "Sandbox enabled by default", { kind: "toggle" }, false, true],
  ["sandbox", "cpu_limit", "CPU limit", { kind: "optional_text" }, true],
  ["sandbox", "memory_limit", "Memory limit", { kind: "optional_text" }, true, false, "memory_limit"],
  ["sandbox", "custom_instruction", "Custom instruction", { kind: "text", multiline: true }, true],
  ["sandbox", "environment", "Environment variables", { kind: "list" }, true, true, "env_list"],
  ["sandbox", "extra_volumes", "Extra volumes", { kind: "list" }, true, true, "volume_list"],
  ["sandbox", "port_mappings", "Port mappings", { kind: "list" }, true, true, "port_mapping_list"],
  ["sandbox", "volume_ignores", "Volume ignores", { kind: "list" }, true, true, "volume_ignore_list"],
  [
    "serve",
    "funnel_port",
    "Funnel port",
    { kind: "select", options: ["443", "8443", "10000"].map((value) => ({ value, label: value })) },
    false,
  ],
];

const MOCK_SCHEMA = ROWS.map(([section, field, label, widget, advanced, elevated, rule]) => ({
  section,
  field,
  label,
  widget,
  advanced,
  category: section,
  description: "",
  web_write: elevated ? ELEV : { policy: "allow" },
  profile_overridable: true,
  validation: { rule: rule ?? "none" },
}));

vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDockerStatus: vi.fn(() => Promise.resolve({ available: false, runtime: null, runtime_name: null })),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  getSandboxLoginStatus: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ acp: {}, sandbox: {}, worktree: {} })),
  getSettingsSchema: vi.fn(() => Promise.resolve(MOCK_SCHEMA)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  createProfile: vi.fn(() => Promise.resolve(true)),
  renameProfile: vi.fn(() => Promise.resolve(true)),
  deleteProfile: vi.fn(() => Promise.resolve(true)),
}));

function renderView(tab: string) {
  return render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={() => {}}
      daemonPlatform="linux"
    />,
  );
}

function expandAdvanced(container: HTMLElement) {
  // Scoped to the tab content, which the Settings tab intro's Details toggle sits outside.
  const trigger = container.querySelector("fieldset button[aria-expanded]") as HTMLButtonElement;
  expect(trigger).toBeTruthy();
  fireEvent.click(trigger);
}

function fieldInputByLabel(
  container: HTMLElement,
  label: string,
  type: "number" | "text",
): HTMLInputElement | HTMLTextAreaElement {
  return within(container).getByRole(type === "number" ? "spinbutton" : "textbox", { name: label }) as
    | HTMLInputElement
    | HTMLTextAreaElement;
}

function commit(input: HTMLInputElement | HTMLTextAreaElement, value: string) {
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value } });
  fireEvent.blur(input);
}

// ListField: open its add input unless a rejected entry left it open, type a value, submit with Enter.
function addListItem(container: HTMLElement, label: string, value: string) {
  const list = within(within(container).getByRole("group", { name: label }));
  const add = list.queryByRole("button", { name: "+ Add" });
  if (add) fireEvent.click(add);
  const input = list.getByRole("textbox", { name: label });
  fireEvent.change(input, { target: { value } });
  fireEvent.keyDown(input, { key: "Enter" });
}

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(resetSettingsStore);

describe("Settings Funnel port", () => {
  // config.toml takes the port quoted, so the select must save a string, not a number.
  it("saves the Funnel port as a quoted string", async () => {
    const { container } = renderView("updates");
    await screen.findByText("Funnel port");
    const label = Array.from(container.querySelectorAll("label")).find((l) => l.textContent === "Funnel port");
    const select = label?.closest("[data-settings-field]")?.querySelector("select") as HTMLSelectElement;
    expect(select).toBeTruthy();

    fireEvent.change(select, { target: { value: "8443" } });

    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ serve: { funnel_port: "8443" } }, "main"),
    );
  });
});

describe("Settings Advanced fold", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("saves sandbox advanced fields, including the derived list validators", async () => {
    const { container } = renderView("sandbox");
    await screen.findByText("Sandbox enabled by default");

    expandAdvanced(container);
    commit(fieldInputByLabel(container, "CPU limit", "text"), "4");
    commit(fieldInputByLabel(container, "Memory limit", "text"), "8g");
    commit(fieldInputByLabel(container, "Custom instruction", "text"), "be terse");

    // Lists exercise both the add (onChange) and validate paths: an invalid
    // entry trips the schema-derived validator, then a valid one commits.
    addListItem(container, "Environment variables", "1bad");
    addListItem(container, "Environment variables", "FOO=bar");
    addListItem(container, "Extra volumes", "nocolon");
    addListItem(container, "Extra volumes", "/h:/c");
    addListItem(container, "Port mappings", "bad");
    addListItem(container, "Port mappings", "3000:3000");
    addListItem(container, "Volume ignores", "../..:/host");
    addListItem(container, "Volume ignores", "node_modules");

    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
        {
          sandbox: { cpu_limit: "4" },
        },
        "main",
      ),
    );
    expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
      {
        sandbox: { environment: ["FOO=bar"] },
      },
      "main",
    );
    expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
      {
        sandbox: { port_mappings: ["3000:3000"] },
      },
      "main",
    );
    expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
      {
        sandbox: { volume_ignores: ["node_modules"] },
      },
      "main",
    );
  });

  it("rejects a port above 65535 on either side and keeps the draft (#5885)", async () => {
    const { container } = renderView("sandbox");
    await screen.findByText("Sandbox enabled by default");
    expandAdvanced(container);

    for (const bad of ["3000:65536", "65536:3000"]) {
      addListItem(container, "Port mappings", bad);
      const list = within(within(container).getByRole("group", { name: "Port mappings" }));
      expect(list.getByText("Must be port:port, ports up to 65535 (e.g. 3000:3000)")).toBeTruthy();
      expect((list.getByRole("textbox", { name: "Port mappings" }) as HTMLInputElement).value).toBe(bad);
    }
    expect(vi.mocked(api.updateSettings)).not.toHaveBeenCalled();

    addListItem(container, "Port mappings", "65535:65535");
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
        { sandbox: { port_mappings: ["65535:65535"] } },
        "main",
      ),
    );
  });
});
