// @vitest-environment jsdom

import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ProjectFormModal } from "../ProjectFormModal";
import type * as Api from "../../lib/api";
import type { ProjectInfo } from "../../lib/types";
import { agent } from "../session-wizard/__tests__/fixtures";

vi.mock("../../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof Api>()),
  createProject: vi.fn(),
  updateProject: vi.fn(),
  getSettingsSchema: vi.fn(),
  fetchAgents: vi.fn(),
  fetchMachineSettings: vi.fn(),
  fetchMcpToggles: vi.fn(),
  fetchSettings: vi.fn(),
}));

function Form({ baseBranch = "develop" }: { baseBranch?: string }) {
  const [open, setOpen] = useState(true);
  return open ? (
    <ProjectFormModal
      profile="alpha"
      initial={{ name: "extra", path: "/repo/extra", scope: "profile", default_base_branch: baseBranch, pinned: true }}
      onClose={() => setOpen(false)}
      onSaved={async () => {}}
    />
  ) : (
    <p>Closed</p>
  );
}
import {
  createProject,
  fetchAgents,
  fetchMachineSettings,
  fetchMcpToggles,
  fetchSettings,
  getSettingsSchema,
  updateProject,
} from "../../lib/api";

const baseField = () => screen.getByPlaceholderText("Global default, then the repo's") as HTMLInputElement;
const mockUpdate = updateProject as ReturnType<typeof vi.fn>;
const mockSchema = getSettingsSchema as ReturnType<typeof vi.fn>;
const mockSettings = fetchMachineSettings as ReturnType<typeof vi.fn>;
const mockAgents = fetchAgents as ReturnType<typeof vi.fn>;

const claude = agent("claude", { display_name: "Claude Code" });
const agentSelect = () => screen.getByRole("combobox", { name: "Default agent" }) as HTMLSelectElement;

beforeEach(() => {
  mockSchema.mockResolvedValue([]);
  mockSettings.mockResolvedValue(null);
  mockAgents.mockResolvedValue([]);
  vi.mocked(fetchMcpToggles).mockResolvedValue({ rows: [], plugins: [] });
  vi.mocked(fetchSettings).mockResolvedValue(null);
  // These rows edit what More options holds, so it starts open as a browser that left it open would.
  localStorage.setItem("aoe-project-form-more-options", "open");
});

afterEach(() => {
  cleanup();
  vi.resetAllMocks();
  vi.unstubAllGlobals();
  localStorage.clear();
});

describe("ProjectFormModal", () => {
  it("toggles MCP servers for an existing project only", async () => {
    render(<Form />);
    expect(await screen.findByTestId("mcp-toggles-project")).toBeTruthy();
    expect(fetchMcpToggles).toHaveBeenCalledWith({ project: "/repo/extra", profile: "alpha" });
    cleanup();

    render(<ProjectFormModal profile="alpha" onClose={() => {}} onSaved={() => {}} />);
    expect(screen.queryByTestId("mcp-toggles-project")).toBeNull();
  });

  it("keeps the edited value and form open when persistence fails", async () => {
    vi.mocked(updateProject).mockResolvedValue({ ok: false, error: "Registry is read-only" });
    render(<Form />);
    expect(baseField().value).toBe("develop");
    fireEvent.change(baseField(), { target: { value: "release" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Registry is read-only");
    expect(baseField().value).toBe("release");
    expect(screen.queryByText("Closed")).toBeNull();
  });

  it.each([
    ["inherit", undefined],
    ["on", true],
    ["off", false],
  ])("creates with the exact served profile and container-start %s override", async (choice, expected) => {
    vi.mocked(createProject).mockResolvedValue({ ok: true });
    const onSaved = vi.fn();
    const onClose = vi.fn();
    render(<ProjectFormModal profile="served" onClose={onClose} onSaved={onSaved} />);
    fireEvent.change(screen.getByPlaceholderText("/path/to/repo"), { target: { value: "/repo/extra" } });
    fireEvent.change(screen.getByText("Start in container").nextElementSibling!, {
      target: { value: choice },
    });
    fireEvent.change(screen.getByText("Worktree").nextElementSibling!, { target: { value: "on" } });
    fireEvent.click(screen.getByRole("button", { name: "Profile-only" }));
    fireEvent.click(screen.getByRole("button", { name: "Add" }));
    await waitFor(() =>
      expect(createProject).toHaveBeenCalledWith(
        expect.objectContaining({
          path: "/repo/extra",
          scope: "profile",
          profile: "served",
          overrides: {
            worktree_enabled: true,
            smart_rename: undefined,
            sandbox_enabled: expected,
          },
        }),
      ),
    );
    await waitFor(() => expect(onClose).toHaveBeenCalledOnce());
    expect(onSaved).toHaveBeenCalledOnce();
  });

  it.each([
    ["on", true],
    ["off", false],
    ["inherit", null],
  ])("patches the container-start %s choice at the unchanged registration identity", async (choice, expected) => {
    vi.mocked(updateProject).mockResolvedValue({ ok: true });
    render(
      <ProjectFormModal
        profile="served"
        initial={{
          name: "friendly",
          path: "/repo/extra",
          scope: "profile",
          pinned: false,
          overrides: { worktree_enabled: false, sandbox_enabled: choice === "on" ? false : true },
        }}
        onClose={() => {}}
        onSaved={() => {}}
      />,
    );
    fireEvent.change(screen.getByText("Start in container").nextElementSibling!, {
      target: { value: choice },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(updateProject).toHaveBeenCalledWith(
        "/repo/extra",
        { scope: "profile", profile: "served" },
        { overrides: { sandbox_enabled: expected } },
      ),
    );
  });

  it.each([
    ["full", "full"],
    ["profile", "profile"],
    ["inherit", null],
  ])("patches the aoe tools reach %s choice and sends nothing for an unchanged one", async (choice, expected) => {
    vi.mocked(updateProject).mockResolvedValue({ ok: true });
    const initial: ProjectInfo = {
      name: "friendly",
      path: "/repo/extra",
      scope: "profile",
      pinned: false,
      overrides: choice === "inherit" ? { mcp_access: "tree" } : {},
    };
    render(<ProjectFormModal profile="served" initial={initial} onClose={() => {}} onSaved={() => {}} />);
    fireEvent.change(screen.getByText("How far a Session's aoe tools reach").nextElementSibling!, {
      target: { value: choice },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(updateProject).toHaveBeenCalledWith(
        "/repo/extra",
        { scope: "profile", profile: "served" },
        { overrides: { mcp_access: expected } },
      ),
    );
  });

  it.each([
    ["nothing changed", "develop", "develop", []],
    ["nothing changed but the stored value is padded", " develop ", " develop ", []],
    ["the base branch is cleared", "develop", "", [{ default_base_branch: null }]],
  ])("patches only an edited base branch when %s", async (_case, stored, value, expected) => {
    mockUpdate.mockResolvedValue({ ok: true });
    render(<Form baseBranch={stored} />);
    fireEvent.change(baseField(), { target: { value } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Closed");
    expect(mockUpdate.mock.calls.map((call) => call[2])).toEqual(expected);
  });

  describe("default agent", () => {
    const editProject = (default_tool: string) =>
      render(
        <ProjectFormModal
          profile="served"
          initial={{
            name: "extra",
            path: "/repo/extra",
            scope: "global",
            pinned: false,
            overrides: { default_tool },
          }}
          onClose={() => {}}
          onSaved={() => {}}
        />,
      );

    it.each([
      ["the profile does not offer it", [claude], "legacy", "legacy (not available)"],
      ["the agent list fails to load", null, "claude", "claude"],
    ])("keeps a stored agent selected and saves other fields when %s", async (_case, agents, stored, label) => {
      mockAgents.mockResolvedValue(agents);
      mockUpdate.mockResolvedValue({ ok: true });
      editProject(stored);
      await act(async () => {});
      expect(screen.getByRole("option", { name: label })).toBeTruthy();
      expect(agentSelect().value).toBe(stored);
      fireEvent.change(baseField(), { target: { value: "release" } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(mockUpdate).toHaveBeenCalledOnce());
      const body = mockUpdate.mock.calls[0]![2];
      expect(body).toEqual({ default_base_branch: "release" });
    });
  });

  describe("per-project plugin settings", () => {
    const field = {
      section: "plugin:acme.kit",
      field: "label",
      category: "Plugins",
      label: "Label",
      description: "",
      widget: { kind: "text" },
      web_write: { policy: "allow" },
      profile_overridable: false,
      validation: { rule: "none" },
      advanced: false,
      per_project: true,
    };
    const globalOnly = { ...field, field: "other", label: "Other", per_project: undefined };

    beforeEach(() => {
      mockSchema.mockResolvedValue([field, globalOnly]);
      mockSettings.mockResolvedValue({ plugins: { "acme.kit": { settings: { label: "global-label" } } } });
    });

    const editProject = (overrides?: ProjectInfo["overrides"], scope: ProjectInfo["scope"] = "global") =>
      render(
        <ProjectFormModal
          profile="served"
          initial={{ name: "extra", path: "/repo/extra", scope, pinned: false, overrides }}
          onClose={() => {}}
          onSaved={() => {}}
        />,
      );

    it("leaves Escape to a list entry being typed", async () => {
      mockSchema.mockResolvedValue([{ ...field, widget: { kind: "list" } }]);
      const onClose = vi.fn();
      render(
        <ProjectFormModal
          profile="served"
          initial={{ name: "extra", path: "/repo/extra", scope: "global", pinned: false }}
          onClose={onClose}
          onSaved={() => {}}
        />,
      );
      fireEvent.click(await screen.findByRole("button", { name: "+ Add" }));
      const entry = document.activeElement!;
      expect(entry.tagName).toBe("INPUT");
      fireEvent.keyDown(entry, { key: "Escape" });
      expect(entry.isConnected).toBe(false);
      expect(onClose).not.toHaveBeenCalled();
    });

    it.each(["global", "profile"] as const)(
      "PATCHes a changed %s project value at the HTTP boundary",
      async (scope) => {
        const actual = await vi.importActual<typeof Api>("../../lib/api");
        mockUpdate.mockImplementation(actual.updateProject);
        const canonical: ProjectInfo = {
          name: "extra",
          path: "/repo/extra",
          scope,
          pinned: false,
          overrides: { worktree_enabled: false, plugin_settings: { "acme.kit": { label: "mine" } } },
        };
        const fetch = vi.fn().mockResolvedValue(
          new Response(JSON.stringify(canonical), {
            headers: {
              "Content-Type": "application/json",
              "aoe-runtime-epoch": "native-test",
              "aoe-runtime-revision": "7",
            },
          }),
        );
        vi.stubGlobal("fetch", fetch);
        editProject({ worktree_enabled: false }, scope);
        const input = await screen.findByDisplayValue("global-label");
        fireEvent.focus(input);
        fireEvent.change(input, { target: { value: "mine" } });
        fireEvent.keyDown(input, { key: "Enter" });
        fireEvent.click(screen.getByRole("button", { name: "Save" }));
        await waitFor(() => expect(fetch).toHaveBeenCalledOnce());
        const [url, init] = fetch.mock.calls[0]!;
        const target = new URL(String(url), "http://dashboard.test");
        expect(target.pathname).toBe("/api/projects/%2Frepo%2Fextra");
        expect(target.searchParams.get("scope")).toBe(scope);
        expect(target.searchParams.get("profile")).toBe(scope === "profile" ? "served" : null);
        expect(init).toMatchObject({ method: "PATCH", headers: { "Content-Type": "application/json" } });
        expect(JSON.parse(String(init.body))).toEqual({
          overrides: { plugin_settings: { "acme.kit": { label: "mine" } } },
        });
        await expect(mockUpdate.mock.results[0]!.value).resolves.toEqual({ ok: true, project: canonical });
      },
    );

    it("'Use global' clears only the saved project value with null over HTTP", async () => {
      const actual = await vi.importActual<typeof Api>("../../lib/api");
      mockUpdate.mockImplementation(actual.updateProject);
      const canonical: ProjectInfo = {
        name: "Canonical registration",
        path: "/repo/extra",
        scope: "global",
        pinned: false,
        overrides: { worktree_enabled: false },
      };
      const fetch = vi.fn().mockResolvedValue(
        new Response(JSON.stringify(canonical), {
          headers: {
            "Content-Type": "application/json",
            "aoe-runtime-epoch": "native-test",
            "aoe-runtime-revision": "8",
          },
        }),
      );
      vi.stubGlobal("fetch", fetch);
      editProject({ worktree_enabled: false, plugin_settings: { "acme.kit": { label: "saved" } } });
      await screen.findByDisplayValue("saved");
      fireEvent.click(screen.getByRole("button", { name: "Use global" }));
      expect(screen.getByDisplayValue("global-label")).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(fetch).toHaveBeenCalledOnce());
      const [url, init] = fetch.mock.calls[0]!;
      const target = new URL(String(url), "http://dashboard.test");
      expect(target.pathname).toBe("/api/projects/%2Frepo%2Fextra");
      expect(target.searchParams.get("scope")).toBe("global");
      expect(target.searchParams.has("profile")).toBe(false);
      expect(init).toMatchObject({ method: "PATCH" });
      expect(JSON.parse(String(init.body))).toEqual({
        overrides: { plugin_settings: { "acme.kit": { label: null } } },
      });
      await expect(mockUpdate.mock.results[0]!.value).resolves.toEqual({ ok: true, project: canonical });
    });
  });
});
