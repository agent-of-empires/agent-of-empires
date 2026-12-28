// @vitest-environment jsdom
// Schema-driven Session and Structured view rows persist through the profile settings path, as in the TUI.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { refreshAgents } from "../../lib/agentDisplayName";

const PROFILES = [{ name: "main", is_default: true }];

const descriptor = (section: string, field: string, label: string, widget: Record<string, unknown>) => ({
  section,
  field,
  label,
  widget,
  category: section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable: true,
  validation: { rule: "none" },
  advanced: false,
});

const SESSION_SCHEMA = [
  descriptor("acp", "acp_defaults", "Structured View Defaults", { kind: "custom", id: "acp-defaults" }),
  descriptor("session", "smart_rename", "Smart Session Rename", { kind: "toggle" }),
  descriptor("session", "delete_to_trash", "Delete to Trash", { kind: "toggle" }),
  descriptor("session", "agent_detect_as", "Treat as", { kind: "list" }),
];

vi.mock("../../lib/agentDisplayName", async (actual) => ({
  ...(await actual<typeof import("../../lib/agentDisplayName")>()),
  refreshAgents: vi.fn(),
}));

vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() => Promise.resolve(SESSION_SCHEMA)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  createProfile: vi.fn(() => Promise.resolve(true)),
  renameProfile: vi.fn(() => Promise.resolve(true)),
  deleteProfile: vi.fn(() => Promise.resolve(true)),
  fetchAgents: vi.fn(() => Promise.resolve([])),
  fetchAcpOptionCatalog: vi.fn(() => Promise.resolve({ version: 1, agents: {} })),
}));

async function renderTab(tab: string, session: Record<string, unknown> = {}, waitFor: string, cityhall = false) {
  vi.mocked(api.fetchSettings).mockResolvedValue({ session, acp: {}, sandbox: {}, worktree: {} } as never);
  const view = render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={() => {}}
      cityhall={cityhall}
    />,
  );
  await screen.findByText(waitFor);
  return view;
}

function toggleByLabel(container: HTMLElement, label: string): HTMLButtonElement {
  return within(container).getByRole("switch", { name: label }) as HTMLButtonElement;
}

function commit(input: HTMLInputElement | HTMLTextAreaElement, value: string) {
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value } });
  fireEvent.blur(input);
}

const expectSaved = (patch: Record<string, unknown>) =>
  waitFor(() => expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(patch, "main"));

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(resetSettingsStore);

describe("Session tab", () => {
  beforeEach(() => vi.clearAllMocks());

  it("persists smart_rename", async () => {
    const { container } = await renderTab("defaults", { smart_rename: true }, "Smart Session Rename");
    fireEvent.click(toggleByLabel(container, "Smart Session Rename"));
    await expectSaved({ session: { smart_rename: false } });
  });

  it("refetches the agents' providers once a custom agent's base is saved", async () => {
    const { container } = await renderTab("defaults", {}, "Treat as");
    expect(refreshAgents).not.toHaveBeenCalled();
    const row = container.querySelector<HTMLElement>('[data-settings-field="session.agent_detect_as"]')!;
    fireEvent.click(within(row).getByText("+ Add"));
    const input = within(row).getByRole("textbox");
    fireEvent.change(input, { target: { value: "work=claude" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await expectSaved({ session: { agent_detect_as: ["work=claude"] } });
    await waitFor(() => expect(refreshAgents).toHaveBeenCalledTimes(1));
  });

  it("saves CityHall's trash toggles through the profile endpoint its boundary allows", async () => {
    const { container } = await renderTab("trash", { delete_to_trash: false }, "Delete to Trash", true);
    fireEvent.click(toggleByLabel(container, "Delete to Trash"));
    await waitFor(() =>
      expect(vi.mocked(api.updateProfileSettings)).toHaveBeenCalledWith("main", { session: { delete_to_trash: true } }),
    );
    expect(vi.mocked(api.updateSettings)).not.toHaveBeenCalled();
  });

  it("persists acp.acp_defaults on the Structured view tab through the raw-JSON fold", async () => {
    const { container } = await renderTab("defaults", {}, "Structured View Defaults");
    fireEvent.click(screen.getByText("Advanced: edit raw JSON"));
    commit(container.querySelector("textarea")!, '{"opencode":{"model":"openai/gpt-5.5","effort":"high"}}');
    await expectSaved({ acp: { acp_defaults: { opencode: { model: "openai/gpt-5.5", effort: "high" } } } });
  });
});
