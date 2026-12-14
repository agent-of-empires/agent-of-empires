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
  resolvePluginOptions: vi.fn(),
  fetchMcpToggles: vi.fn(),
  fetchSettings: vi.fn(),
}));

function Form({
  saved = async () => {},
  baseBranch = "develop",
}: {
  saved?: () => Promise<void>;
  baseBranch?: string;
}) {
  const [open, setOpen] = useState(true);
  return open ? (
    <ProjectFormModal
      profile="alpha"
      initial={{ name: "extra", path: "/repo/extra", scope: "profile", default_base_branch: baseBranch, pinned: true }}
      onClose={() => setOpen(false)}
      onSaved={saved}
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
  resolvePluginOptions,
  updateProject,
} from "../../lib/api";

const baseField = () => screen.getByPlaceholderText("Global default, then the repo's") as HTMLInputElement;
const mockCreate = createProject as ReturnType<typeof vi.fn>;
const mockUpdate = updateProject as ReturnType<typeof vi.fn>;
const mockSchema = getSettingsSchema as ReturnType<typeof vi.fn>;
const mockSettings = fetchMachineSettings as ReturnType<typeof vi.fn>;
const mockResolve = resolvePluginOptions as ReturnType<typeof vi.fn>;
const mockAgents = fetchAgents as ReturnType<typeof vi.fn>;

const claude = agent("claude", { display_name: "Claude Code" });
const codex = agent("codex", { display_name: "Codex" });
const agentSelect = () => screen.getByRole("combobox", { name: "Default agent" }) as HTMLSelectElement;

beforeEach(() => {
  mockSchema.mockResolvedValue([]);
  mockSettings.mockResolvedValue(null);
  mockResolve.mockResolvedValue([]);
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
  it("folds what new sessions get under More options, summarised, and remembers it opened in this browser", () => {
    localStorage.removeItem("aoe-project-form-more-options");
    render(<Form />);
    // One accessible name in both states; the summary describes the folded button.
    const more = screen.getByRole("button", { name: "More options for new sessions in this project" });
    expect(more.getAttribute("aria-expanded")).toBe("false");
    expect(more.getAttribute("aria-controls"), "no dangling reference while folded").toBeNull();
    expect(document.getElementById(more.getAttribute("aria-describedby")!)?.textContent).toBe(
      "base develop · worktree, container and rename: global",
    );
    expect(screen.queryByRole("group")).toBeNull();

    fireEvent.click(more);
    const group = screen.getByRole("group", { name: "New sessions in this project" });
    expect(screen.getByRole("button", { name: "More options for new sessions in this project" })).toBe(more);
    expect(more.getAttribute("aria-expanded")).toBe("true");
    expect(more.getAttribute("aria-controls")).toBe(group.id);
    for (const label of [
      "Base branch",
      "Worktree",
      "Start in container",
      "Smart rename",
      "Default agent",
      "How far a Session's aoe tools reach",
    ])
      expect(group.contains(screen.getByText(label)), label).toBe(true);
    expect(group.contains(screen.getByText("Path"))).toBe(false);
    cleanup();

    render(<ProjectFormModal profile="alpha" onClose={() => {}} onSaved={() => {}} />);
    expect(screen.getByRole("group", { name: "New sessions in this project" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /More options/ }));
    cleanup();
    render(<Form />);
    const folded = screen.getByRole("button", { name: /More options/ });
    expect(folded.getAttribute("aria-expanded")).toBe("false");

    fireEvent.click(folded);
    fireEvent.change(screen.getByText("How far a Session's aoe tools reach").nextElementSibling!, {
      target: { value: "tree" },
    });
    fireEvent.click(folded);
    expect(document.getElementById(folded.getAttribute("aria-describedby")!)?.textContent, "a set reach").toBe(
      "base develop · tools own tree · worktree, container and rename: global",
    );
  });

  it("names the global value each default inherits, once settings load", async () => {
    vi.mocked(fetchSettings).mockResolvedValue({
      worktree: { enabled: true },
      sandbox: { enabled_by_default: false },
      session: { smart_rename: true },
    } as unknown as Awaited<ReturnType<typeof fetchSettings>>);
    render(<Form />);
    const inherited = (label: string) =>
      (screen.getByText(label).nextElementSibling as HTMLSelectElement).options[0]!.textContent;
    await waitFor(() => expect(inherited("Worktree")).toBe("Global default (on)"));
    expect(inherited("Start in container")).toBe("Global default (off)");
    expect(inherited("Smart rename")).toBe("Global default (on)");
    expect(fetchSettings).toHaveBeenCalledWith("alpha");
  });

  it("names a default's value only for a profile project, since a global one reaches every profile", async () => {
    vi.mocked(fetchSettings).mockResolvedValue({
      worktree: { enabled: true },
      sandbox: { enabled_by_default: false },
      session: { smart_rename: true },
    } as unknown as Awaited<ReturnType<typeof fetchSettings>>);
    render(<ProjectFormModal profile="alpha" onClose={() => {}} onSaved={async () => {}} />);
    const inherited = () =>
      ["Worktree", "Start in container", "Smart rename"].map(
        (label) => (screen.getByText(label).nextElementSibling as HTMLSelectElement).options[0]!.textContent,
      );
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("alpha"));
    await act(async () => {});
    expect(inherited(), "Add, global scope").toEqual(["Global default", "Global default", "Global default"]);
    fireEvent.click(screen.getByRole("button", { name: "Profile-only" }));
    expect(inherited(), "Add, profile scope").toEqual([
      "Global default (on)",
      "Global default (off)",
      "Global default (on)",
    ]);
  });

  it("keeps the defaults' labels plain when the profile's settings fail to load", async () => {
    vi.mocked(fetchSettings).mockRejectedValue(new Error("offline"));
    render(<Form />);
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("alpha"));
    await act(async () => {});
    expect(
      ["Worktree", "Start in container", "Smart rename"].map(
        (label) => (screen.getByText(label).nextElementSibling as HTMLSelectElement).options[0]!.textContent,
      ),
    ).toEqual(["Global default", "Global default", "Global default"]);
  });

  it("shows an existing project's fixed scope in the footer", () => {
    render(<Form />);
    expect(screen.getByText("Scope: Profile-only")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Profile-only" })).toBeNull();
  });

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

  it("stays open until the committed registry refresh finishes", async () => {
    vi.mocked(updateProject).mockResolvedValue({ ok: true });
    let finishRefresh!: () => void;
    const refresh = new Promise<void>((resolve) => {
      finishRefresh = resolve;
    });
    let refreshing = false;
    render(
      <Form
        saved={() => {
          refreshing = true;
          return refresh;
        }}
      />,
    );
    fireEvent.change(baseField(), { target: { value: "release" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(refreshing).toBe(true));
    expect(screen.queryByText("Closed")).toBeNull();
    expect(baseField().value).toBe("release");
    finishRefresh();
    await screen.findByText("Closed");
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

  it("creates a project with the chosen aoe tools reach", async () => {
    vi.mocked(createProject).mockResolvedValue({ ok: true });
    render(<ProjectFormModal profile="served" onClose={() => {}} onSaved={() => {}} />);
    fireEvent.change(screen.getByPlaceholderText("/path/to/repo"), { target: { value: "/repo/extra" } });
    fireEvent.change(screen.getByText("How far a Session's aoe tools reach").nextElementSibling!, {
      target: { value: "profile" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add" }));
    await waitFor(() =>
      expect(createProject).toHaveBeenCalledWith(
        expect.objectContaining({ overrides: expect.objectContaining({ mcp_access: "profile" }) }),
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

  it("pre-selects 'Off' for smart-rename when the project has that override set", () => {
    render(
      <ProjectFormModal
        profile="alpha"
        initial={{
          name: "extra",
          path: "/repo/extra",
          scope: "global",
          pinned: false,
          overrides: { smart_rename: false },
        }}
        onClose={() => {}}
        onSaved={() => {}}
      />,
    );

    const smartRenameSelect = screen.getByText("Smart rename").nextElementSibling as HTMLSelectElement;
    expect(smartRenameSelect.value).toBe("off");
  });

  describe("default agent", () => {
    const editProject = (default_tool?: string, stored?: ProjectInfo["overrides"]) =>
      render(
        <ProjectFormModal
          profile="served"
          initial={{
            name: "extra",
            path: "/repo/extra",
            scope: "global",
            pinned: false,
            overrides: default_tool ? { ...stored, default_tool } : stored,
          }}
          onClose={() => {}}
          onSaved={() => {}}
        />,
      );

    it.each([
      ["an agent is picked", "codex", "codex"],
      ["'Use profile default' is kept", "", undefined],
    ])("creates with the right default_tool when %s", async (_case, pick, expected) => {
      mockAgents.mockResolvedValue([claude, codex]);
      mockCreate.mockResolvedValue({ ok: true });
      render(<ProjectFormModal profile="served" onClose={() => {}} onSaved={() => {}} />);
      await screen.findByRole("option", { name: "Codex" });
      fireEvent.change(screen.getByPlaceholderText("/path/to/repo"), { target: { value: "/repo/extra" } });
      fireEvent.change(agentSelect(), { target: { value: pick } });
      fireEvent.click(screen.getByRole("button", { name: "Add" }));
      await waitFor(() => expect(mockCreate).toHaveBeenCalledOnce());
      const overrides = mockCreate.mock.calls[0]![0].overrides;
      expect(overrides.default_tool).toBe(expected);
    });

    it.each([
      ["picking another agent", "codex", { overrides: { default_tool: "codex" } }],
      ["picking 'Use profile default'", "", { overrides: { default_tool: null } }],
    ])("patches only the stored agent when %s", async (_case, pick, expected) => {
      mockAgents.mockResolvedValue([claude, codex]);
      mockUpdate.mockResolvedValue({ ok: true });
      editProject("claude", { worktree_enabled: false, sandbox_enabled: true });
      await screen.findByRole("option", { name: "Codex" });
      expect(agentSelect().value).toBe("claude");
      fireEvent.change(agentSelect(), { target: { value: pick } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(mockUpdate).toHaveBeenCalledOnce());
      expect(mockUpdate.mock.calls[0]![2]).toEqual(expected);
    });

    it.each([
      ["Worktree", "worktree_enabled"],
      ["Smart rename", "smart_rename"],
    ])("patches only %s when it is the one override changed", async (label, key) => {
      mockUpdate.mockResolvedValue({ ok: true });
      editProject("claude", { worktree_enabled: false, smart_rename: false, sandbox_enabled: false });
      fireEvent.change(screen.getByText(label).nextElementSibling!, { target: { value: "on" } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(mockUpdate).toHaveBeenCalledOnce());
      expect(mockUpdate.mock.calls[0]![2]).toEqual({ overrides: { [key]: true } });
    });

    it("offers installed built-in and custom agents but not uninstalled built-ins", async () => {
      mockAgents.mockResolvedValue([
        claude,
        agent("aider", { display_name: "Aider", installed: false }),
        agent("mine", { display_name: "Mine", kind: "custom", installed: false }),
      ]);
      editProject();
      await screen.findByRole("option", { name: "Mine" });
      expect(screen.getAllByRole("option", { name: /Claude Code|Aider|Mine/ }).map((o) => o.textContent)).toEqual([
        "Claude Code",
        "Mine",
      ]);
      expect(screen.getByRole("option", { name: "Use profile default" })).toBeTruthy();
      expect(mockAgents).toHaveBeenCalledWith("served");
    });

    it("shows a stored agent under its plain name while the agent list loads", () => {
      mockAgents.mockReturnValue(new Promise(() => {}));
      editProject("legacy");
      expect(screen.getByRole("option", { name: "legacy" })).toBeTruthy();
      expect(screen.queryByRole("option", { name: "legacy (not available)" })).toBeNull();
    });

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

    it("lists only per_project fields, seeded with the global value", async () => {
      editProject();
      await screen.findByDisplayValue("global-label");
      expect(screen.queryByText("Other")).toBeNull();
      expect(screen.getByText("Using the global value")).toBeTruthy();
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

    it("resolves a dependent control from the effective sibling values, global-only ones included", async () => {
      const agent = { ...field, field: "agent", label: "Agent" };
      const mode = { ...field, field: "mode", label: "Mode", per_project: undefined };
      const model = {
        ...field,
        field: "model",
        label: "Model",
        widget: { kind: "dynamic_select", source: "acp.models", depends_on: ["agent", "mode"] },
      };
      mockSchema.mockResolvedValue([agent, mode, model]);
      mockSettings.mockResolvedValue({ plugins: { "acme.kit": { settings: { agent: "claude", mode: "fast" } } } });
      editProject();

      const input = await screen.findByDisplayValue("claude");
      await waitFor(() => expect(mockResolve).toHaveBeenLastCalledWith("acme.kit", "acp.models", ["claude", "fast"]));

      fireEvent.focus(input);
      fireEvent.change(input, { target: { value: "codex" } });
      fireEvent.keyDown(input, { key: "Enter" });
      await waitFor(() => expect(mockResolve).toHaveBeenLastCalledWith("acme.kit", "acp.models", ["codex", "fast"]));

      fireEvent.click(screen.getAllByRole("button", { name: "Use global" })[0]!);
      await waitFor(() => expect(mockResolve).toHaveBeenLastCalledWith("acme.kit", "acp.models", ["claude", "fast"]));
    });

    it("sends the value in the create payload", async () => {
      mockCreate.mockResolvedValue({ ok: true });
      render(<ProjectFormModal profile="served" onClose={() => {}} onSaved={() => {}} />);
      const input = await screen.findByDisplayValue("global-label");
      fireEvent.change(screen.getByPlaceholderText("/path/to/repo"), { target: { value: "/repo/extra" } });
      fireEvent.focus(input);
      fireEvent.change(input, { target: { value: "mine" } });
      fireEvent.keyDown(input, { key: "Enter" });
      fireEvent.click(screen.getByRole("button", { name: "Add" }));

      await waitFor(() =>
        expect(mockCreate).toHaveBeenCalledWith(
          expect.objectContaining({
            overrides: expect.objectContaining({ plugin_settings: { "acme.kit": { label: "mine" } } }),
          }),
        ),
      );
    });
  });
});
