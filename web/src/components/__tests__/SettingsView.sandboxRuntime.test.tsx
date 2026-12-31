// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { resetSettingsStore } from "../../lib/settingsStore";
import type { DockerStatusResponse } from "../../lib/types";

const SCHEMA = [
  {
    section: "sandbox",
    field: "container_runtime",
    label: "Container runtime",
    widget: {
      kind: "select",
      options: [
        { value: "docker", label: "Docker" },
        { value: "podman", label: "Podman" },
      ],
    },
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
  fetchDockerStatus: vi.fn(),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  getSandboxLoginStatus: vi.fn(() => Promise.resolve({ state: "needed", running: false, heldSessions: 0 })),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateProfileSettings: vi.fn(),
  updateSettings: vi.fn(),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
}));

const mocked = vi.mocked(api);
const status = (runtime: string, available: boolean): DockerStatusResponse => ({
  installed: true,
  available,
  runtime,
  runtime_name: runtime,
});
const picker = () => screen.findByRole<HTMLSelectElement>("combobox", { name: "Container runtime" });

beforeEach(() => {
  resetSettingsStore();
  mocked.fetchSettings.mockResolvedValue({ sandbox: { container_runtime: "docker" } });
  mocked.fetchDockerStatus.mockResolvedValue(status("docker", false));
});
afterEach(cleanup);

const view = <SettingsView onClose={() => {}} tab="sandbox" onSelectTab={() => {}} onServerAboutRefresh={() => {}} />;

describe("Settings > Sandbox runtime status", () => {
  it("reads the status again after the picker saves, showing none until it answers", async () => {
    mocked.updateSettings.mockResolvedValue("committed");
    render(view);
    await screen.findByText("Not running");
    let answer!: (s: DockerStatusResponse) => void;
    mocked.fetchDockerStatus.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    fireEvent.change(await picker(), { target: { value: "podman" } });
    await waitFor(() => expect(screen.queryByText("Not running")).toBeNull());
    answer(status("podman", true));
    await screen.findByText("Running");
    expect(mocked.updateSettings).toHaveBeenCalledWith({ sandbox: { container_runtime: "podman" } }, "main");
  });

  it("keeps focus on the picker when the status arrives", async () => {
    let answer!: (s: DockerStatusResponse) => void;
    mocked.fetchDockerStatus.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    render(view);
    const select = await picker();
    select.focus();
    answer(status("docker", false));
    await screen.findByText("Not running");
    expect(document.activeElement).toBe(select);
  });

  it("reads the status again once a fetch confirms an uncertain save", async () => {
    mocked.updateSettings.mockResolvedValue("uncertain");
    render(view);
    await screen.findByText("Not running");
    const [reads, checks] = [mocked.fetchSettings.mock.calls.length, mocked.fetchDockerStatus.mock.calls.length];
    let confirm!: (s: unknown) => void;
    mocked.fetchSettings.mockReturnValueOnce(new Promise((resolve) => (confirm = resolve)));
    fireEvent.change(await picker(), { target: { value: "podman" } });
    // The first re-read can land before the change is on the server and still see the old runtime.
    await waitFor(() => expect(mocked.fetchSettings.mock.calls.length).toBeGreaterThan(reads));
    await waitFor(() => expect(mocked.fetchDockerStatus.mock.calls.length).toBeGreaterThan(checks));
    mocked.fetchDockerStatus.mockResolvedValue(status("podman", true));
    confirm({ sandbox: { container_runtime: "podman" } });
    await screen.findByText("Running");
  });

  it("reads the status again when the resend of a lost save commits", async () => {
    let commit!: (o: "committed") => void;
    mocked.updateSettings.mockResolvedValueOnce("uncertain").mockReturnValueOnce(new Promise((r) => (commit = r)));
    render(view);
    await screen.findByText("Not running");
    fireEvent.change(await picker(), { target: { value: "podman" } });
    // The fetch after the lost save still shows Docker, so the store sends it again.
    await waitFor(() => expect(mocked.updateSettings).toHaveBeenCalledTimes(2));
    mocked.fetchDockerStatus.mockResolvedValue(status("podman", true));
    commit("committed");
    await screen.findByText("Running");
  });
});
