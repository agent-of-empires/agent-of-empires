// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SuggestionsSettings } from "../SuggestionsSettings";
import type { PresetFocus } from "../SuggestionPresetEditor";
import { useSuggestionsSnapshot } from "../useSuggestionsSnapshot";
import { expandTemplate } from "../../../lib/suggestionTemplate";
import type { SettingsFieldDescriptor, SuggestionPreset, SuggestionsSnapshot } from "../../../lib/types";
import { loadSettings, resetSettingsStore, saveField, useProfileSettings } from "../../../lib/settingsStore";

const api = vi.hoisted(() => ({
  fetchSuggestions: vi.fn(),
  fetchAgents: vi.fn(),
  fetchSuggestionPresets: vi.fn(),
  runSuggestionFix: vi.fn(),
  updateSuggestionPrefs: vi.fn(),
  updateSuggestionSource: vi.fn(),
  putSuggestionPreset: vi.fn(),
  putSuggestionAutoStart: vi.fn(),
  resetSuggestionPreset: vi.fn(),
  fetchSuggestionMappings: vi.fn(),
  putSuggestionMapping: vi.fn(),
  deleteSuggestionMapping: vi.fn(),
  fetchProjects: vi.fn(),
  fetchSettings: vi.fn(),
  updateSettings: vi.fn(),
}));
vi.mock("../../../lib/api", () => api);

const ok = { ok: true, data: undefined };
api.fetchSuggestionMappings.mockResolvedValue([]);
const PRESET: SuggestionPreset = {
  agent: "claude",
  view: "structured",
  worktree: true,
  sandbox: false,
  yolo: false,
  prompt: "/aoe-review {pr-number}",
};
const PRESETS = [
  { provider_id: "gh", criterion: "review-requested", customized: false, preset: PRESET, defaults: PRESET },
  {
    provider_id: "gh",
    criterion: "ci-failed",
    customized: true,
    preset: { ...PRESET, view: "terminal", prompt: "" },
    defaults: PRESET,
  },
];
const snapshot = (): SuggestionsSnapshot => ({
  prefs: {
    homepage: true,
    sidebar: false,
    refresh_minutes: 15,
    show_source_ref: true,
    provider_order: ["gh", "lin"],
  },
  providers: [
    {
      id: "gh",
      name: "GitHub",
      status: "ok",
      enabled: true,
      updated_at: Math.floor(Date.now() / 1000) - 120,
      sources: [
        {
          criterion: "review-requested",
          label: "Review requests",
          description: "Review requested",
          enabled: true,
          variables: ["pr-number", "repo", "org", "branch"],
        },
        {
          criterion: "ci-failed",
          label: "CI failures",
          description: "",
          enabled: false,
          variables: ["branch"],
        },
        { criterion: "new-issues", label: "New issues", description: "", enabled: true, variables: [] },
      ],
    },
    { id: "lin", name: "Linear", status: "error", error: "API key rejected.", enabled: true, sources: [] },
  ],
  items: [
    {
      id: "1",
      provider_id: "gh",
      title: "T",
      reason: "r",
      source_url: "",
      source_ref: "o/r#7",
      preview: "",
      criterion: "review-requested",
      mapping_key: "github.com/o/r",
      variables: { "pr-number": "4562" },
      draft: { title: "T", prompt: "plugin prompt" },
      dismissed: true,
    },
  ],
});

function Harness({
  readOnly,
  onOpenSuggestions,
  presetFocus,
}: {
  readOnly: boolean;
  onOpenSuggestions: (dismissed: boolean) => void;
  presetFocus?: PresetFocus;
}) {
  const { snapshot, failed, reload } = useSuggestionsSnapshot();
  return (
    <SuggestionsSettings
      snapshot={snapshot}
      failed={failed}
      reload={reload}
      readOnly={readOnly}
      onOpenSuggestions={onOpenSuggestions}
      presetFocus={presetFocus}
    />
  );
}

function open(
  props: {
    readOnly?: boolean;
    presetFocus?: PresetFocus;
    presets?: typeof PRESETS;
    mappings?: unknown[];
    asAgentProvider?: boolean;
  } = {},
) {
  const snap = snapshot();
  let presets = props.presets ?? PRESETS;
  if (props.asAgentProvider) {
    snap.providers[0]!.id = "builtin.agent";
    snap.items.forEach((item) => (item.provider_id = "builtin.agent"));
    presets = presets.map((p) => ({ ...p, provider_id: "builtin.agent" }));
  }
  api.fetchSuggestions.mockResolvedValue(snap);
  api.fetchSuggestionPresets.mockResolvedValue(presets);
  api.fetchAgents.mockResolvedValue([
    { name: "claude", display_name: "Claude Code", kind: "builtin", installed: true },
    { name: "codex", display_name: "Codex", kind: "builtin", installed: true },
  ]);
  api.fetchSuggestionMappings.mockResolvedValue((props.mappings ?? []) as never);
  api.fetchProjects.mockResolvedValue([{ name: "aoe", path: "/p/aoe", scope: "global", pinned: false }]);
  for (const f of [
    api.updateSuggestionPrefs,
    api.updateSuggestionSource,
    api.putSuggestionPreset,
    api.resetSuggestionPreset,
    api.putSuggestionMapping,
    api.deleteSuggestionMapping,
  ]) {
    f.mockResolvedValue(ok);
  }
  const onOpenSuggestions = vi.fn();
  render(
    <Harness
      readOnly={props.readOnly ?? false}
      onOpenSuggestions={onOpenSuggestions}
      presetFocus={props.presetFocus}
    />,
  );
  return onOpenSuggestions;
}

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("SuggestionsSettings", () => {
  it("lists Sources and Kinds, and writes prefs, kinds and order", async () => {
    open();
    await screen.findByText("Updated 2 min ago");
    expect(screen.getByText(/Couldn't refresh: API key rejected\./)).toBeTruthy();
    expect(screen.getByText("Drag to set which source comes first, or Alt+↑/↓ on a focused row.")).toBeTruthy();

    fireEvent.click(screen.getByRole("switch", { name: "Show in the sidebar" }));
    await waitFor(() => expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ sidebar: true }));
    fireEvent.click(screen.getByRole("switch", { name: "Show where each one comes from" }));
    await waitFor(() => expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ show_source_ref: false }));
    fireEvent.click(screen.getByRole("switch", { name: "Show Linear suggestions" }));
    await waitFor(() => expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ provider_enabled: { lin: false } }));

    const kinds = screen.getByRole("region", { name: "GitHub kinds" });
    expect(within(kinds).getByText("Claude Code \u00b7 Structured view \u00b7 worktree")).toBeTruthy();
    expect(within(kinds).getByText("Not suggested")).toBeTruthy();
    fireEvent.click(within(kinds).getByRole("switch", { name: "Suggest CI failures" }));
    await waitFor(() => expect(api.updateSuggestionSource).toHaveBeenCalledWith("gh", "ci-failed", true));
  });

  it("reorders sources by keyboard and writes the Advanced settings", async () => {
    const openFull = open();
    await screen.findByText("Updated 2 min ago");
    // Only kinds whose text comes from other people carry the warning.
    expect(screen.getAllByText(/^From other people\./)).toHaveLength(1);

    fireEvent.keyDown(screen.getByLabelText("Source GitHub"), { key: "ArrowDown", altKey: true });
    await waitFor(() => expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ provider_order: ["lin", "gh"] }));
    fireEvent.keyDown(screen.getByLabelText("Source GitHub"), { key: "ArrowUp", altKey: true });
    expect(api.updateSuggestionPrefs).not.toHaveBeenCalledWith({ provider_order: ["gh", "lin"] });

    fireEvent.change(screen.getByLabelText("Check for new suggestions every"), { target: { value: "60" } });
    await waitFor(() => expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ refresh_minutes: 60 }));
    expect(screen.getByText("1 hidden.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Show" }));
    expect(openFull).toHaveBeenCalledWith(true);
    // The old per-kind checkboxes, prompt templates page and unreviewed start are gone.
    expect(screen.queryByText(/Start without review/)).toBeNull();
    expect(screen.queryByText(/Prompt templates/)).toBeNull();
  });

  it("shows the agent-usage note and runs the plugin's fix", async () => {
    const snap = snapshot();
    snap.providers[0].uses_agent = true;
    snap.providers[1].fix = { label: "Fix in Linear settings" };
    api.fetchSuggestions.mockResolvedValue(snap);
    api.fetchAgents.mockResolvedValue([]);
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.runSuggestionFix.mockResolvedValue(ok);
    render(<Harness readOnly={false} onOpenSuggestions={vi.fn()} />);
    expect((await screen.findByText(/Uses your Agent's usage/)).textContent).toContain("Updated");
    expect(screen.getAllByText(/Uses your Agent's usage/)).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Fix in Linear settings" }));
    await waitFor(() => expect(api.runSuggestionFix).toHaveBeenCalledWith("lin"));
  });

  it("disables every control when read-only", async () => {
    open({ readOnly: true });
    await screen.findByText("Updated 2 min ago");
    for (const sw of screen.getAllByRole("switch")) expect((sw as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByLabelText("Check for new suggestions every") as HTMLSelectElement).disabled).toBe(true);
  });

  it("edits a kind's preset: the fields show it, the prompt previews, Save sends the whole preset", async () => {
    open();
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    await screen.findByText(/Edit \u00b7 Review requests/);
    expect((screen.getByLabelText("Agent") as HTMLSelectElement).value).toBe("claude");
    expect(screen.getByRole("radio", { name: "Structured" }).getAttribute("aria-checked")).toBe("true");
    expect(screen.getByText("For #7: /aoe-review 4562")).toBeTruthy();

    fireEvent.change(screen.getByLabelText("Agent"), { target: { value: "codex" } });
    fireEvent.click(screen.getByRole("radio", { name: "Terminal" }));
    // Base border/bg utilities would override the selected ones, so the picked view must not carry them.
    const picked = screen.getByRole("radio", { name: "Terminal" }).className;
    expect(picked).toContain("border-brand-500");
    expect(picked).not.toContain("border-surface-700");
    expect(screen.getByRole("radio", { name: "Structured" }).className).not.toContain("border-brand-500");
    fireEvent.click(screen.getByRole("switch", { name: "Sandbox" }));
    fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
    fireEvent.change(screen.getByLabelText("GitHub review-requested prompt"), { target: { value: "Review {repo}" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(api.putSuggestionPreset).toHaveBeenCalledWith("gh", "review-requested", {
        agent: "codex",
        view: "terminal",
        worktree: true,
        sandbox: true,
        yolo: true,
        prompt: "Review {repo}",
      }),
    );
    // Back on the list once the save and reload land.
    await screen.findByRole("button", { name: "Edit Review requests" });
  });

  it("does not offer a structured-only agent", async () => {
    open();
    api.fetchAgents.mockResolvedValue([
      { name: "aoe-agent", display_name: "aoe-agent", kind: "builtin", installed: true, structured_only: true },
      { name: "codex", display_name: "Codex", kind: "builtin", installed: true },
    ]);
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    const picker = (await screen.findByLabelText("Agent")) as HTMLSelectElement;
    // Only the loaded list offers codex; the stored agent shows before it lands.
    await waitFor(() => expect([...picker.options].map((o) => o.value)).toContain("codex"));
    expect([...picker.options].map((o) => o.value)).not.toContain("aoe-agent");
  });

  it("the preview keeps the prompt's line breaks and spacing, and a save sends them unchanged", async () => {
    open();
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    await screen.findByText(/Edit \u00b7 Review requests/);
    const multi = "Review {repo}\n\n1. Find it.   Then run:\n2. Done";
    fireEvent.change(screen.getByLabelText("GitHub review-requested prompt"), { target: { value: multi } });
    const preview = screen.getByTestId("preset-preview");
    // The text holds the breaks; white-space: pre-wrap is what keeps a browser from folding them.
    expect(preview.textContent).toContain("\n\n1. Find it.   Then run:\n2. Done");
    expect(preview.className).toContain("whitespace-pre-wrap");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(api.putSuggestionPreset).toHaveBeenCalledWith(
        "gh",
        "review-requested",
        expect.objectContaining({ prompt: multi }),
      ),
    );
  });

  it("auto start is off until confirmed, says who wrote the text, and mentions yolo only when the preset has it", async () => {
    api.putSuggestionAutoStart.mockResolvedValue(ok);
    for (const yolo of [false, true]) {
      cleanup();
      api.putSuggestionAutoStart.mockClear();
      open({ presets: [{ ...PRESETS[0]!, preset: { ...PRESET, yolo } }, PRESETS[1]!] });
      fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
      const toggle = await screen.findByRole("switch", { name: "Auto start" });
      expect(toggle.getAttribute("aria-checked")).toBe("false");
      fireEvent.click(toggle);
      // Nothing is saved before the warning is accepted.
      const dialog = screen.getByRole("alertdialog", { name: "Turn on auto start" });
      expect(api.putSuggestionAutoStart).not.toHaveBeenCalled();
      expect(dialog.textContent).toContain("launches an agent on text written by others (issue and PR content)");
      expect(dialog.textContent).toContain("no human check");
      expect(dialog.textContent).toContain("right away");
      expect(/YOLO mode/.test(dialog.textContent ?? "")).toBe(yolo);
      fireEvent.change(within(dialog).getByLabelText("Auto start limit per refresh"), { target: { value: "5" } });
      fireEvent.change(within(dialog).getByLabelText("Auto start in-flight limit per Project"), {
        target: { value: "2" },
      });
      fireEvent.click(within(dialog).getByLabelText("Count finished Sessions until archived or trashed"));
      fireEvent.click(within(dialog).getByRole("button", { name: "Turn on auto start" }));
      await waitFor(() =>
        expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", true, 5, 2, true),
      );
    }
  });

  it("a kind with auto start on says so on its row", async () => {
    const snap = snapshot();
    snap.providers[0]!.sources[0]!.auto_start = { cap: 3, in_flight: 2, retained: false };
    api.fetchSuggestions.mockResolvedValue(snap);
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.fetchAgents.mockResolvedValue([]);
    render(<Harness readOnly={false} onOpenSuggestions={() => {}} />);
    expect(await screen.findByText("Auto start · up to 3 per refresh, 2 in flight per Project")).toBeTruthy();
  });

  it("the Agent kind has no auto start switch", async () => {
    open({ asAgentProvider: true });
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    await screen.findByRole("switch", { name: "Yolo mode" });
    expect(screen.queryByRole("switch", { name: "Auto start" })).toBeNull();
  });

  it("a kind with auto start on shows its limit and turns off at once", async () => {
    api.putSuggestionAutoStart.mockResolvedValue(ok);
    const snap = snapshot();
    snap.providers[0]!.sources[0]!.auto_start = { cap: 3, in_flight: 3 };
    api.fetchSuggestions.mockResolvedValue(snap);
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.fetchAgents.mockResolvedValue([]);
    render(<Harness readOnly={false} onOpenSuggestions={() => {}} />);
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    const toggle = await screen.findByRole("switch", { name: "Auto start" });
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    expect((screen.getByLabelText("Auto start limit per refresh") as HTMLSelectElement).value).toBe("3");
    expect((screen.getByLabelText("Auto start in-flight limit per Project") as HTMLSelectElement).value).toBe("3");
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", false, 3, 3, false),
    );
  });

  it("a kind with auto start on offers every limit and saves either one on its own", async () => {
    const snap = snapshot();
    snap.providers[0]!.sources[0]!.auto_start = { cap: 4, in_flight: 7 };
    // The server stores each save, and the refresh after it returns what is stored.
    api.putSuggestionAutoStart.mockImplementation(async (_provider, _criterion, _enabled, cap, inFlight, retained) => {
      snap.providers[0]!.sources[0]!.auto_start = { cap, in_flight: inFlight, retained };
      return ok;
    });
    api.fetchSuggestions.mockImplementation(async () => JSON.parse(JSON.stringify(snap)));
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.fetchAgents.mockResolvedValue([]);
    render(<Harness readOnly={false} onOpenSuggestions={() => {}} />);
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    const cap = (await screen.findByLabelText("Auto start limit per refresh")) as HTMLSelectElement;
    const inFlight = screen.getByLabelText("Auto start in-flight limit per Project") as HTMLSelectElement;
    expect([...cap.options].map((o) => o.value)).toEqual(["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]);
    expect([...inFlight.options].map((o) => o.value)).toEqual(["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]);

    fireEvent.change(cap, { target: { value: "5" } });
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", true, 5, 7, false),
    );
    // The refresh exposes the saved cap, so the in-flight edit keeps it.
    await waitFor(() =>
      expect((screen.getByLabelText("Auto start limit per refresh") as HTMLSelectElement).value).toBe("5"),
    );
    fireEvent.change(inFlight, { target: { value: "2" } });
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", true, 5, 2, false),
    );
    fireEvent.click(screen.getByLabelText("Count finished Sessions until archived or trashed"));
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", true, 5, 2, true),
    );
  });

  it("keeps saved values when the refresh after a save fails", async () => {
    const snap = snapshot();
    snap.providers[0]!.sources[0]!.auto_start = { cap: 3, in_flight: 3, retained: false };
    api.putSuggestionAutoStart.mockResolvedValue(ok);
    api.fetchSuggestions.mockResolvedValueOnce(JSON.parse(JSON.stringify(snap))).mockResolvedValue(null);
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.fetchAgents.mockResolvedValue([]);
    render(<Harness readOnly={false} onOpenSuggestions={() => {}} />);
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    const retained = (await screen.findByLabelText(
      "Count finished Sessions until archived or trashed",
    )) as HTMLInputElement;
    fireEvent.click(retained);
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenCalledWith("gh", "review-requested", true, 3, 3, true),
    );
    await waitFor(() => expect(api.fetchSuggestions).toHaveBeenCalledTimes(2));
    const inFlight = screen.getByLabelText("Auto start in-flight limit per Project") as HTMLSelectElement;
    await waitFor(() => expect(inFlight.disabled).toBe(false));
    expect(retained.checked).toBe(true);
    fireEvent.change(inFlight, { target: { value: "2" } });
    await waitFor(() =>
      expect(api.putSuggestionAutoStart).toHaveBeenLastCalledWith("gh", "review-requested", true, 3, 2, true),
    );
  });

  it("a preset with no prompt uses the plugin's, and typing one replaces it", async () => {
    open({ presets: [{ ...PRESETS[0]!, preset: { ...PRESET, prompt: null } }, PRESETS[1]!] });
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    expect(await screen.findByText("For #7: plugin prompt")).toBeTruthy();
    expect(screen.getByText(/Uses GitHub's own prompt until you type one/)).toBeTruthy();
    fireEvent.change(screen.getByLabelText("GitHub review-requested prompt"), { target: { value: "Mine" } });
    expect(screen.getByRole("button", { name: "Reset to GitHub's prompt" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(api.putSuggestionPreset).toHaveBeenCalledWith(
        "gh",
        "review-requested",
        expect.objectContaining({ prompt: "Mine" }),
      ),
    );
  });

  it("Cancel leaves the preset alone, and Reset deletes a customized one", async () => {
    open();
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(api.putSuggestionPreset).not.toHaveBeenCalled();

    fireEvent.click(await screen.findByRole("button", { name: "Edit CI failures" }));
    const reset = await screen.findByRole("button", { name: "Reset to GitHub's settings" });
    fireEvent.click(reset);
    await waitFor(() => expect(api.resetSuggestionPreset).toHaveBeenCalledWith("gh", "ci-failed"));
  });

  it("moves focus into a sub-view and back to the control that opened it", async () => {
    open();
    const edit = await screen.findByRole("button", { name: "Edit CI failures" });
    edit.focus();
    fireEvent.click(edit);
    const back = await screen.findByRole("button", { name: /\u2190 CI failures/ });
    await waitFor(() => expect(document.activeElement).toBe(back));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: "Edit CI failures" })));

    const advanced = screen.getByText("Advanced").closest("details")!;
    fireEvent.click(screen.getByText("Advanced"));
    await waitFor(() => expect(advanced.open).toBe(true));
    const linked = document.querySelector<HTMLElement>('[data-focus-key="linked"]')!;
    fireEvent.click(linked);
    const linkedBack = await screen.findByRole("button", { name: /\u2190 Suggestions/ });
    await waitFor(() => expect(document.activeElement).toBe(linkedBack));
    fireEvent.click(linkedBack);
    await waitFor(() => expect(document.activeElement).toBe(document.querySelector('[data-focus-key="linked"]')));
    expect(screen.getByText("Advanced").closest("details")!.open).toBe(true);
  });

  it("keeps the editor open and shows the error when saving fails", async () => {
    open();
    api.putSuggestionPreset.mockResolvedValueOnce({ ok: false, error: "unknown agent", stale: false });
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    fireEvent.click(await screen.findByRole("button", { name: "Save" }));
    expect((await screen.findByRole("alert")).textContent).toContain("unknown agent");
    expect(screen.getByText(/Edit \u00b7 Review requests/)).toBeTruthy();
  });

  it("says so when the snapshot reload fails, and Retry reloads", async () => {
    open();
    await screen.findByText("Updated 2 min ago");
    api.fetchSuggestions.mockResolvedValueOnce(null);
    fireEvent.click(screen.getByRole("switch", { name: "Show in the sidebar" }));
    await screen.findByText(/Could not reload suggestions/);
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(screen.queryByText(/Could not reload suggestions/)).toBeNull());
  });

  it("opens straight on a focused preset and returns to the suggestions view", async () => {
    const openFull = open({
      presetFocus: { providerId: "gh", criterion: "review-requested", returnToSuggestions: true },
    });
    await screen.findByText(/Edit \u00b7 Review requests/);
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(openFull).toHaveBeenCalledWith(false);
  });

  it("opens the editor when a focus arrives after mount, once per focus", async () => {
    api.fetchSuggestions.mockResolvedValue(snapshot());
    api.fetchSuggestionPresets.mockResolvedValue(PRESETS);
    api.fetchAgents.mockResolvedValue([]);
    const focus = () => ({ providerId: "gh", criterion: "review-requested" });
    const view = render(<Harness readOnly={false} onOpenSuggestions={vi.fn()} />);
    await screen.findByText("Updated 2 min ago");
    view.rerender(<Harness readOnly={false} onOpenSuggestions={vi.fn()} presetFocus={focus()} />);
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await screen.findByText("Updated 2 min ago");
    // A fresh object with the same values (an App re-render) must not reopen it.
    view.rerender(<Harness readOnly={false} onOpenSuggestions={vi.fn()} presetFocus={focus()} />);
    expect(screen.queryByText(/Edit \u00b7 Review requests/)).toBeNull();
  });

  it("a new focus while the editor is open edits and saves that kind, not the last one's draft", async () => {
    open();
    cleanup();
    const view = render(
      <Harness
        readOnly={false}
        onOpenSuggestions={vi.fn()}
        presetFocus={{ providerId: "gh", criterion: "review-requested" }}
      />,
    );
    await screen.findByText(/Edit \u00b7 Review requests/);
    view.rerender(
      <Harness
        readOnly={false}
        onOpenSuggestions={vi.fn()}
        presetFocus={{ providerId: "gh", criterion: "ci-failed" }}
      />,
    );
    await screen.findByText(/Edit \u00b7 CI failures/);
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(api.putSuggestionPreset).toHaveBeenCalledWith("gh", "ci-failed", PRESETS[1]!.preset));
  });

  it("a save that lands after leaving its editor does not close the next one", async () => {
    open();
    let land: (v: typeof ok) => void = () => {};
    api.putSuggestionPreset.mockReturnValueOnce(new Promise((resolve) => (land = resolve)));
    fireEvent.click(await screen.findByRole("button", { name: "Edit Review requests" }));
    fireEvent.click(await screen.findByRole("button", { name: "Save" }));
    fireEvent.click(screen.getByRole("button", { name: /\u2190 Review requests/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Edit CI failures" }));
    await screen.findByText(/Edit \u00b7 CI failures/);
    await act(async () => land(ok));
    await waitFor(() => expect(api.fetchSuggestions.mock.calls.length).toBeGreaterThan(1));
    expect(screen.getByText(/Edit \u00b7 CI failures/)).toBeTruthy();
  });

  describe("Linked repos", () => {
    const openLinked = async () => {
      open();
      fireEvent.click(await screen.findByText("Advanced"));
      const row = screen.getByText("Linked repos").closest("div.flex") as HTMLElement;
      fireEvent.click(within(row).getByRole("button", { name: "Edit" }));
      return (await screen.findByLabelText("Link github.com/o/r")) as HTMLSelectElement;
    };

    it("the Advanced row counts linked repos", async () => {
      open({
        mappings: [
          { key: "a", projects: [{ name: "aoe", path: "/p/aoe" }] },
          { key: "b", projects: [{ name: "aoe", path: "/p/aoe" }] },
          { key: "c", projects: [] },
        ],
      });
      fireEvent.click(await screen.findByText("Advanced"));
      expect(await screen.findByText("2 repos linked to Projects.")).toBeTruthy();
    });

    it("links a repo to a Project", async () => {
      const select = await openLinked();
      expect(screen.getByText("0 repos linked to Projects.")).toBeTruthy();
      expect(screen.getByText("No Project linked")).toBeTruthy();
      await waitFor(() => expect(select.disabled).toBe(false));
      fireEvent.change(select, { target: { value: "/p/aoe" } });
      await waitFor(() => expect(api.putSuggestionMapping).toHaveBeenCalledWith("gh", "github.com/o/r", ["/p/aoe"]));
    });

    it("locks the controls until a save and its reload finish", async () => {
      let finish: (v: typeof ok) => void = () => {};
      const select = await openLinked();
      api.putSuggestionMapping.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
      await waitFor(() => expect(select.disabled).toBe(false));
      fireEvent.change(select, { target: { value: "/p/aoe" } });
      await waitFor(() => expect(api.putSuggestionMapping).toHaveBeenCalled());
      expect(select.disabled).toBe(true);
      finish(ok);
      await waitFor(() => expect(select.disabled).toBe(false));
    });

    it("keeps the controls locked after a failed reload until Retry succeeds", async () => {
      const select = await openLinked();
      await waitFor(() => expect(select.disabled).toBe(false));
      api.fetchSuggestionMappings.mockResolvedValueOnce(null);
      fireEvent.change(select, { target: { value: "/p/aoe" } });
      await screen.findByText(/Could not reload linked repos/);
      expect(select.disabled).toBe(true);
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
      await waitFor(() => expect(select.disabled).toBe(false));
      expect(screen.queryByText(/Could not reload linked repos/)).toBeNull();
    });
  });
});

describe("provider source settings", () => {
  const field = (key: string, label: string, advanced = true): SettingsFieldDescriptor => ({
    section: "plugin:gh",
    field: key,
    category: "Plugins",
    label,
    description: "",
    widget: { kind: "text" },
    web_write: { policy: "allow" },
    profile_overridable: false,
    validation: { rule: "none" },
    advanced,
    default: "",
  });
  const SCHEMA = [
    field("suggestion_ignore", "Ignored GitHub suggestion sources"),
    field("token_path", "Token path", false),
  ];

  // Saves the way SettingsView's Plugins tab does: the settings store over PATCH /api/settings.
  function PluginHarness({ readOnly = false }: { readOnly?: boolean }) {
    const { snapshot, failed, reload } = useSuggestionsSnapshot();
    const { settings } = useProfileSettings("main");
    return (
      <SuggestionsSettings
        snapshot={snapshot}
        failed={failed}
        reload={reload}
        readOnly={readOnly}
        pluginSettings={{
          schema: SCHEMA,
          settings,
          onSaveField: (section, f, value) =>
            saveField("main", section, f, value, () => api.updateSettings({ [section]: { [f]: value } }, "main")),
        }}
      />
    );
  }

  it("shows each provider's suggestion_ settings unfolded and saves them as plugin settings", async () => {
    resetSettingsStore();
    api.fetchSuggestions.mockResolvedValue(snapshot());
    api.fetchSettings.mockResolvedValue({ plugins: { gh: { settings: { suggestion_ignore: "acme" } } } });
    api.updateSettings.mockResolvedValue("committed");
    await loadSettings("main");
    render(<PluginHarness />);

    const section = await screen.findByRole("region", { name: "GitHub source settings" });
    expect(screen.queryByRole("region", { name: "Linear source settings" })).toBeNull();
    expect(within(section).queryByText("Token path")).toBeNull();
    expect(within(section).queryByText("Advanced")).toBeNull();
    const input = within(section).getByDisplayValue("acme");
    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: "acme, acme/widgets" } });
    fireEvent.blur(input);
    await waitFor(() =>
      expect(api.updateSettings).toHaveBeenCalledWith(
        { "plugin:gh": { suggestion_ignore: "acme, acme/widgets" } },
        "main",
      ),
    );
  });

  it("keeps a provider's source settings visible but disabled when read-only", async () => {
    resetSettingsStore();
    api.fetchSuggestions.mockResolvedValue(snapshot());
    api.fetchSettings.mockResolvedValue({ plugins: { gh: { settings: { suggestion_ignore: "acme" } } } });
    await loadSettings("main");
    render(<PluginHarness readOnly />);
    const section = await screen.findByRole("region", { name: "GitHub source settings" });
    expect(within(section).getByDisplayValue("acme").matches(":disabled")).toBe(true);
  });
});

describe("expandTemplate", () => {
  it("substitutes known names once and leaves the rest as typed", () => {
    expect(expandTemplate("{a} {b} {a{c}}", { a: "{b}", c: "1" })).toBe("{b} {b} {a1}");
  });

  it("leaves inherited object names as typed", () => {
    expect(expandTemplate("{toString} {constructor} {a}", { a: "1" })).toBe("{toString} {constructor} 1");
  });
});
