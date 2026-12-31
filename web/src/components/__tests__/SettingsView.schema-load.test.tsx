// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { SettingsView } from "../SettingsView";
import { ElevationPrompt } from "../ElevationPrompt";
import { installFetchErrorToasts } from "../../lib/fetchInterceptor";
import { resetSettingsStore } from "../../lib/settingsStore";
import * as api from "../../lib/api";

const PROFILES = [{ name: "main", is_default: true }];

const WORKTREE_SCHEMA = [
  {
    section: "worktree",
    field: "path_template",
    category: "Worktree",
    label: "Path Template",
    description: "",
    widget: { kind: "text" },
    web_write: { policy: "requires_elevation", reason: "host filesystem" },
    profile_overridable: true,
    validation: { rule: "none" },
    advanced: false,
  },
];

const SKILLS_SCHEMA = [
  {
    ...WORKTREE_SCHEMA[0],
    section: "skills",
    field: "auto_propagate",
    label: "Give skills to each Agent",
    widget: { kind: "toggle" },
    profile_overridable: false,
  },
];

vi.mock("../../lib/api", async (original) => ({
  ...(await original<typeof api>()),
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchSkills: vi.fn(() => Promise.resolve({ skills: [], roots: [] })),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ worktree: {} })),
  getSettingsSchema: vi.fn(),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
}));

function renderView(tab: string, field?: string, readOnly = false) {
  return render(
    <>
      <SettingsView
        onClose={() => {}}
        tab={tab}
        onSelectTab={vi.fn()}
        onServerAboutRefresh={() => {}}
        field={field}
        readOnly={readOnly}
      />
      <ElevationPrompt />
    </>,
  );
}

const server = setupServer();
beforeAll(() => {
  installFetchErrorToasts();
  server.listen({ onUnhandledRequest: "error" });
});
afterAll(() => server.close());
afterEach(() => server.resetHandlers());
beforeEach(() => {
  resetSettingsStore();
  vi.mocked(api.getSettingsSchema)
    .mockReset()
    .mockResolvedValue(WORKTREE_SCHEMA as never);
  vi.mocked(api.fetchSettings)
    .mockReset()
    .mockResolvedValue({ worktree: {} } as never);
});

describe("SettingsView schema load", () => {
  it("shows an error + retry when the schema fails, then recovers", async () => {
    vi.mocked(api.getSettingsSchema).mockResolvedValueOnce(null);
    Element.prototype.scrollIntoView = vi.fn();
    renderView("worktrees", "worktree.path_template");

    // First fetch returned null -> error surfaced, not a blank tab.
    await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
    const retry = screen.getByRole("button", { name: "Retry" });

    // Retry refetches; the second call returns the schema and fields render.
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByText("Path Template")).toBeTruthy());
    expect(screen.queryByText("Failed to load settings schema.")).toBeNull();
    expect(vi.mocked(api.getSettingsSchema)).toHaveBeenCalledTimes(2);
    // A ?field= deep link waits for the successful load, so Retry completes it.
    expect(document.querySelector(".animate-settings-highlight")?.getAttribute("data-settings-field")).toBe(
      "worktree.path_template",
    );
  });

  it.each(["schema loading", "schema failed", "settings loading"])(
    "keeps the Skills library usable during %s",
    async (state) => {
      vi.mocked(api.getSettingsSchema).mockImplementation(() =>
        state === "schema loading"
          ? new Promise<never>(() => {})
          : Promise.resolve(state === "schema failed" ? null : (SKILLS_SCHEMA as never)),
      );
      if (state === "settings loading") vi.mocked(api.fetchSettings).mockImplementation(() => new Promise(() => {}));
      renderView("skills");
      if (state === "settings loading") {
        await waitFor(() => expect(screen.queryByText("Loading settings schema...")).toBeNull());
      } else {
        await screen.findByText(
          state === "schema failed" ? "Failed to load settings schema." : "Loading settings schema...",
        );
      }
      fireEvent.click(screen.getByRole("button", { name: "+ New skill" }));
      expect(screen.getByRole("textbox", { name: "New skill directory" })).toBeTruthy();
      expect(screen.queryByRole("switch", { name: "Give skills to each Agent" })).toBeNull();
    },
  );

  it("saves the Skills switch through global settings only after passphrase confirmation", async () => {
    vi.mocked(api.getSettingsSchema).mockResolvedValue(SKILLS_SCHEMA as never);
    vi.mocked(api.fetchSettings).mockResolvedValue({ skills: { auto_propagate: false } } as never);
    let elevated = false;
    const writes: unknown[] = [];
    server.use(
      http.patch("/api/settings", async ({ request }) => {
        expect(new URL(request.url).searchParams.get("profile")).toBe("main");
        if (!elevated) return HttpResponse.json({ error: "elevation_required" }, { status: 403 });
        writes.push(await request.json());
        return new HttpResponse(null, { status: 204 });
      }),
      http.post("/api/login/elevate", async ({ request }) => {
        expect(await request.json()).toEqual({ passphrase: "secret" });
        elevated = true;
        return HttpResponse.json({ elevated_until_secs: 900 });
      }),
    );
    renderView("skills", "skills.auto_propagate");
    const control = await screen.findByRole("switch", { name: "Give skills to each Agent" });
    expect(screen.queryByTestId("settings-profile-picker")).toBeNull();
    expect(document.querySelector(".animate-settings-highlight")?.getAttribute("data-settings-field")).toBe(
      "skills.auto_propagate",
    );
    fireEvent.click(control);
    await screen.findByRole("dialog", { name: "Confirm passphrase" });
    await waitFor(() => expect(control.getAttribute("aria-checked")).toBe("false"));
    expect(writes).toEqual([]);
    fireEvent.change(screen.getByLabelText("Passphrase"), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    fireEvent.click(control);
    await waitFor(() => expect(writes).toEqual([{ skills: { auto_propagate: true } }]));
    await waitFor(() => expect(control.getAttribute("aria-checked")).toBe("true"));
  });

  it("preserves an edited skill when a same-page settings search focuses Sharing", async () => {
    vi.mocked(api.getSettingsSchema).mockResolvedValue(SKILLS_SCHEMA as never);
    const skill: api.SkillSummary = {
      directory: "mine",
      name: "Mine",
      description: "Managed instructions",
      provenance: { kind: "aoe-managed" },
      provenanceLabel: "aoe-managed",
      writable: true,
    };
    vi.mocked(api.fetchSkills).mockResolvedValueOnce({ skills: [skill], roots: [] });
    server.use(
      http.get("/api/skills/aoe-managed/mine", () => HttpResponse.json({ ...skill, content: "Original instructions" })),
    );
    renderView("skills");
    const editor = await screen.findByRole("textbox", { name: "SKILL.md content" });
    fireEvent.change(editor, { target: { value: "Unsaved instructions" } });
    fireEvent.change(screen.getByPlaceholderText("Search settings..."), { target: { value: "Give skills" } });
    fireEvent.click(await screen.findByTestId("settings-search-hit-skills-auto_propagate"));
    await waitFor(() =>
      expect(document.querySelector(".animate-settings-highlight")?.getAttribute("data-settings-field")).toBe(
        "skills.auto_propagate",
      ),
    );
    expect((screen.getByRole("textbox", { name: "SKILL.md content" }) as HTMLTextAreaElement).value).toBe(
      "Unsaved instructions",
    );
    expect(screen.getByRole("button", { name: "Save" }).hasAttribute("disabled")).toBe(false);
  });

  it("retries a failed Skills schema in read-only mode without enabling writes", async () => {
    vi.mocked(api.getSettingsSchema)
      .mockResolvedValueOnce(null)
      .mockResolvedValue(SKILLS_SCHEMA as never);
    renderView("skills", undefined, true);
    await screen.findByText("Failed to load settings schema.");
    const retry = screen.getByRole("button", { name: "Retry" });
    expect(retry.matches(":disabled")).toBe(false);
    expect(screen.getByRole("button", { name: "+ New skill" }).matches(":disabled")).toBe(true);

    fireEvent.click(retry);
    const control = await screen.findByRole("switch", { name: "Give skills to each Agent" });
    expect(screen.queryByText("Failed to load settings schema.")).toBeNull();
    expect(vi.mocked(api.getSettingsSchema)).toHaveBeenCalledTimes(2);
    expect(control.matches(":disabled")).toBe(true);
    expect(screen.getByRole("button", { name: "+ New skill" }).matches(":disabled")).toBe(true);
  });
});
