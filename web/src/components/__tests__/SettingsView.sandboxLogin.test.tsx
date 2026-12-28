// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import { resetSettingsStore } from "../../lib/settingsStore";

const SCHEMA = [
  {
    section: "sandbox",
    field: "shared_credential",
    label: "shared_credential",
    widget: { kind: "toggle" },
    advanced: false,
    category: "sandbox",
    description: "",
    web_write: { policy: "allow" },
    profile_overridable: false,
    validation: { rule: "none" },
  },
];

vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDockerStatus: vi.fn(() => Promise.resolve({ available: false, runtime: null, runtime_name: null })),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  getSandboxLoginStatus: vi.fn(() => Promise.resolve({ state: "needed", running: false, heldSessions: 0 })),
  fetchSettings: vi.fn(() => Promise.resolve({ sandbox: { shared_credential: false } })),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
}));

beforeEach(resetSettingsStore);
afterEach(cleanup);

const view = (readOnly = false) => (
  <SettingsView
    onClose={() => {}}
    tab="sandbox"
    onSelectTab={() => {}}
    onServerAboutRefresh={() => {}}
    readOnly={readOnly}
  />
);

describe("SettingsView sandbox login row", () => {
  it("shows no Log in button on a read-only server", async () => {
    render(view(true));
    await screen.findByText("Sandbox login: needed");
    expect(screen.queryByRole("button", { name: /^Log in/ })).toBeNull();
  });
});
