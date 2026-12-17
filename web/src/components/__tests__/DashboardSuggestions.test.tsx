// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { DashboardSuggestions } from "../DashboardSuggestions";
import { setServerDown } from "../../lib/connectionState";
import type { SuggestionItem, SuggestionsSnapshot } from "../../lib/types";

const {
  fetchSuggestions,
  prepareSuggestion,
  refreshSuggestions,
  dismissSuggestion,
  restoreSuggestion,
  startSuggestion,
  wide,
} = vi.hoisted(() => ({
  startSuggestion: vi.fn(),
  fetchSuggestions: vi.fn(),
  prepareSuggestion: vi.fn(),
  refreshSuggestions: vi.fn(),
  dismissSuggestion: vi.fn(),
  restoreSuggestion: vi.fn(),
  wide: { value: true },
}));

const { updateSuggestionSource, updateSuggestionPrefs } = vi.hoisted(() => ({
  updateSuggestionSource: vi.fn(),
  updateSuggestionPrefs: vi.fn(),
}));

vi.mock("../../lib/api", () => ({
  startSuggestion,
  fetchAgents: () => Promise.resolve(null),
  fetchSuggestionPresets: () => Promise.resolve(null),
  fetchSuggestions,
  prepareSuggestion,
  refreshSuggestions,
  dismissSuggestion,
  restoreSuggestion,
  updateSuggestionSource,
  updateSuggestionPrefs,
}));
vi.mock("../../hooks/useIsWideViewport", () => ({
  useIsWideViewport: () => wide.value,
}));

const mk = (n: number, over: Partial<SuggestionItem> = {}): SuggestionItem => ({
  id: `i${n}`,
  provider_id: "github",
  title: `Item ${n}`,
  reason: "Assigned to you",
  source_url: `https://example.test/${n}`,
  source_ref: `ex/${n}`,
  preview: "",
  project: "aoe",
  criterion: "assigned",
  draft: { title: `Item ${n}`, prompt: "p" },
  dismissed: false,
  ...over,
});
/** A dismissed item: once a suggestion has existed, the section stays to say why nothing shows. */
const GONE = mk(9, { dismissed: true });
const PREFS: SuggestionsSnapshot["prefs"] = {
  homepage: true,
  sidebar: false,
  refresh_minutes: 15,
  show_source_ref: true,
  provider_order: [],
};
const snap = (items: SuggestionItem[], status: "ok" | "pending" = "ok"): SuggestionsSnapshot => ({
  items,
  providers: [{ id: "github", name: "GitHub", status, enabled: true, sources: [] }],
  prefs: PREFS,
});
const ok = { ok: true, data: undefined };

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.restoreAllMocks();
  setServerDown(false);
  wide.value = true;
});

const renderIt = (props: Partial<Parameters<typeof DashboardSuggestions>[0]> = {}) =>
  render(<DashboardSuggestions onPrepare={vi.fn()} onViewAll={vi.fn()} onOpenSession={vi.fn()} {...props} />);

describe("DashboardSuggestions", () => {
  it("says when every installed provider is off, and turns them on in one click", async () => {
    const off: SuggestionsSnapshot = {
      ...snap([GONE]),
      providers: [
        {
          id: "github",
          name: "GitHub",
          status: "pending",
          enabled: false,
          sources: [],
        },
      ],
    };
    fetchSuggestions.mockResolvedValueOnce(off).mockResolvedValue(snap([mk(1)]));
    updateSuggestionPrefs.mockResolvedValue(ok);
    renderIt();
    expect((await screen.findByTestId("suggestions-off")).textContent).toBe(
      "Suggestions are off: GitHub is installed but turned off. Turn it on",
    );
    expect(screen.queryByText(/Getting your first suggestions|Nothing to suggest/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Turn it on" }));
    await waitFor(() =>
      expect(updateSuggestionPrefs).toHaveBeenCalledWith({
        provider_enabled: { github: true },
      }),
    );
    expect(await screen.findByText("Item 1")).toBeTruthy();
    expect(screen.queryByTestId("suggestions-off")).toBeNull();
  });

  it("read-only, the off note says where to turn a provider on instead of offering it", async () => {
    fetchSuggestions.mockResolvedValue({
      ...snap([GONE]),
      providers: [
        {
          id: "github",
          name: "GitHub",
          status: "pending",
          enabled: false,
          sources: [],
        },
        {
          id: "linear",
          name: "Linear",
          status: "pending",
          enabled: false,
          sources: [],
        },
      ],
    });
    renderIt({ readOnly: true });
    expect((await screen.findByTestId("suggestions-off")).textContent).toBe(
      "Suggestions are off: GitHub, Linear are installed but turned off. Read-only: this dashboard can't turn them on.",
    );
    expect(screen.queryByRole("button", { name: /Turn/ })).toBeNull();
  });

  it("renders nothing when the homepage setting is off", async () => {
    fetchSuggestions.mockResolvedValue({
      ...snap([mk(1)]),
      prefs: { ...PREFS, homepage: false },
    });
    const { container } = renderIt();
    await waitFor(() => expect(fetchSuggestions).toHaveBeenCalled());
    await act(async () => {});
    expect(container.innerHTML).toBe("");
  });

  it("shows the source reference above the title unless it is blank or hidden", async () => {
    for (const [shown, ref, expected] of [
      [true, "acme/widgets#7", "acme/widgets#7"],
      [true, "", null],
      [false, "acme/widgets#7", null],
    ] as const) {
      fetchSuggestions.mockResolvedValue({
        ...snap([mk(1, { source_ref: ref })]),
        prefs: { ...PREFS, show_source_ref: shown },
      });
      const { unmount } = renderIt();
      expect((await screen.findByText(/Assigned to you/)).textContent).toBe("Assigned to you · aoe");
      expect(screen.queryByTestId("suggestion-source-ref")?.textContent ?? null).toBe(expected);
      unmount();
    }
  });

  it("links its source reference to the associated record when it is http(s)", async () => {
    fetchSuggestions.mockResolvedValue(snap([mk(1)]));
    const { unmount } = renderIt();
    const link = await screen.findByTestId("suggestion-source-ref");
    const anchor = link.querySelector("a")!;
    expect(anchor.getAttribute("href")).toBe("https://example.test/1");
    expect(anchor.getAttribute("target")).toBe("_blank");
    expect(anchor.getAttribute("title")).toBe("Open in GitHub");
    unmount();
    fetchSuggestions.mockResolvedValue(snap([mk(2, { source_url: "javascript:alert(1)" })]));
    renderIt();
    await screen.findByText("Item 2");
    expect(screen.getByTestId("suggestion-source-ref").querySelector("a")).toBeNull();
  });

  it("Start runs the preset without opening the wizard; Start with changes prepares the prefill", async () => {
    fetchSuggestions.mockResolvedValue(snap([mk(1)]));
    startSuggestion.mockResolvedValue({
      kind: "started",
      sessionId: "s1",
      title: "T",
    });
    const onPrepare = vi.fn();
    renderIt({ onPrepare });
    fireEvent.click(await screen.findByRole("button", { name: "Start" }));
    await waitFor(() => expect(startSuggestion).toHaveBeenCalledWith("github", "i1", {}));
    expect(onPrepare).not.toHaveBeenCalled();

    prepareSuggestion.mockResolvedValue({
      ok: true,
      data: {
        title: "T",
        initial_prompt: "do it",
        source_ref: "ex/1",
        project: { name: "aoe", path: "/p" },
        tool: "claude",
        customized: true,
        yolo: false,
        sandbox: false,
        worktree: true,
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "Start options" }));
    fireEvent.click(screen.getByRole("menuitem", { name: /^Start with changes/ }));
    await waitFor(() => expect(onPrepare).toHaveBeenCalled());
    expect(prepareSuggestion).toHaveBeenCalledWith("github", "i1");
    expect(onPrepare.mock.calls[0][0]).toMatchObject({
      path: "/p",
      initialPrompt: "do it",
      tool: "claude",
    });
  });

  it("Stop suggesting turns the item's kind off, says where to turn it back on, and can be undone", async () => {
    const withKind = (items: SuggestionItem[]): SuggestionsSnapshot => ({
      items,
      prefs: PREFS,
      providers: [
        {
          id: "github",
          name: "GitHub",
          status: "ok",
          enabled: true,
          sources: [
            {
              criterion: "assigned",
              label: "Assigned issues",
              description: "",
              enabled: true,
              variables: [],
            },
          ],
        },
      ],
    });
    fetchSuggestions.mockResolvedValueOnce(withKind([mk(1)])).mockResolvedValue(withKind([mk(1, { dismissed: true })]));
    dismissSuggestion.mockResolvedValue(ok);
    updateSuggestionSource.mockResolvedValue(ok);
    renderIt();
    fireEvent.click(await screen.findByRole("button", { name: "Dismiss" }));
    await screen.findByText(/Dismissed/);
    expect(screen.queryByText(/Settings › Suggestions/)).toBeNull();
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Stop suggesting assigned issues",
      }),
    );
    await waitFor(() => expect(updateSuggestionSource).toHaveBeenCalledWith("github", "assigned", false));
    expect((await screen.findByText(/^Stopped suggesting assigned issues\./)).closest("div")!.textContent).toBe(
      "Stopped suggesting assigned issues.Undo·Turn it back on in Settings › Suggestions.",
    );
    fireEvent.click(screen.getByRole("button", { name: "Undo" }));
    await waitFor(() => expect(updateSuggestionSource).toHaveBeenLastCalledWith("github", "assigned", true));
    expect(
      await screen.findByRole("button", {
        name: "Stop suggesting assigned issues",
      }),
    ).toBeTruthy();
    expect(screen.getByText(/Dismissed/)).toBeTruthy();
  });

  it("read-only disables Start, drops Dismiss, and shows the note", async () => {
    fetchSuggestions.mockResolvedValue(snap([mk(1)]));
    renderIt({ readOnly: true });
    const start = await screen.findByRole("button", { name: "Start" });
    expect((start as HTMLButtonElement).disabled).toBe(true);
    expect(start.getAttribute("title")).toBe("Read-only: can't create Sessions");
    expect(screen.queryByRole("button", { name: "Dismiss" })).toBeNull();
    expect(
      (
        screen.getByRole("button", {
          name: "Start options",
        }) as HTMLButtonElement
      ).disabled,
    ).toBe(true);
    // The Home page already says it is read-only.
    expect(screen.queryByText(/read-only/i)).toBeNull();
  });

  it("a failed first load shows one inline error with Try again", async () => {
    fetchSuggestions.mockResolvedValueOnce(null).mockResolvedValue(snap([mk(1)]));
    renderIt();
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Could not load suggestions.");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("button", { name: "Start" })).toBeTruthy();
  });

  it("a failed refresh keeps Try again, which refreshes again", async () => {
    fetchSuggestions.mockResolvedValue({
      ...snap([GONE]),
      providers: [
        {
          id: "github",
          name: "GitHub",
          status: "error",
          error: "gh is not signed in",
          enabled: true,
          sources: [],
        },
      ],
    });
    refreshSuggestions.mockResolvedValue({
      ok: false,
      error: "Refresh failed.",
    });
    renderIt();
    fireEvent.click(await screen.findByRole("button", { name: "Refresh" }));
    expect((await screen.findByRole("alert")).textContent).toBe("Refresh failed. Try again");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(refreshSuggestions).toHaveBeenCalledTimes(2));
  });
});
