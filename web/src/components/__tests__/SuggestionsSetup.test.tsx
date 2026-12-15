// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SuggestionsSetupHint } from "../SuggestionsSetupHint";
import { SuggestionsSetupSheet } from "../SuggestionsSetupSheet";
import { tabStops } from "../../hooks/useFocusTrap";
import { safeGetItem } from "../../lib/safeStorage";
import { reportFeatureUse } from "../../lib/featureUse";
import { clearFeaturedSuggestionSources } from "../../lib/featuredSuggestionSources";
import type { SuggestionProvider, SuggestionsSnapshot } from "../../lib/types";

const api = vi.hoisted(() => ({
  fetchSuggestions: vi.fn(),
  discoverPlugins: vi.fn(),
  previewPluginInstall: vi.fn(),
  startPluginInstall: vi.fn(),
  runSuggestionChecks: vi.fn(),
  refreshSuggestions: vi.fn(),
  updateSuggestionPrefs: vi.fn(),
}));
const hydration = vi.hoisted(() => ({ done: true, listeners: [] as Array<() => void> }));

vi.mock("../../lib/api", () => api);
vi.mock("../../lib/webUiHydration", () => ({
  isWebUiStateHydrated: () => hydration.done,
  onWebUiStateHydrated: (listener: () => void) => {
    hydration.listeners.push(listener);
    return () => {
      hydration.listeners = hydration.listeners.filter((l) => l !== listener);
    };
  },
}));
vi.mock("../settings/PluginInstallConsentModal", () => ({
  PluginInstallConsentModal: ({ onApprove }: { onApprove: () => void }) => (
    <button onClick={onApprove}>approve-consent</button>
  ),
}));
vi.mock("../settings/PluginJobProgressModal", () => ({
  PluginJobProgressModal: ({ onClose }: { onClose: (succeeded: boolean) => void }) => (
    <>
      <button onClick={() => onClose(true)}>close-job</button>
      <button onClick={() => onClose(false)}>fail-job</button>
    </>
  ),
}));

const github = {
  slug: "agent-of-empires/plugin-github",
  html_url: "https://github.com/agent-of-empires/plugin-github",
  description: "Assigned issues and review requests.",
  stars: 1,
  badge: "featured" as const,
  suggestions: true,
  install_command: "aoe plugin install gh:agent-of-empires/plugin-github",
  source_avatar_url: "",
};
const linear = {
  ...github,
  slug: "agent-of-empires/plugin-linear",
  install_command: "aoe plugin install gh:agent-of-empires/plugin-linear",
};

const prefs = { homepage: true, sidebar: false, refresh_minutes: 30, provider_order: [] };
const snapshot = (
  providers: SuggestionProvider[],
  over: Partial<SuggestionsSnapshot["prefs"]> = {},
): SuggestionsSnapshot => ({
  providers,
  items: [],
  prefs: { ...prefs, ...over },
});
const check = (id: string, status: "ok" | "fail", extra = {}) => ({
  id,
  label: `Label ${id}`,
  status,
  detail: "",
  fix: "",
  ...extra,
});
const provider = (over: Partial<SuggestionProvider> = {}): SuggestionProvider => ({
  id: "github",
  name: "GitHub",
  status: "ok",
  enabled: true,
  sources: [],
  checks: [],
  ...over,
});

const renderHint = (props = {}) => {
  const onOpenMarketplace = vi.fn();
  const onFinished = vi.fn();
  const view = render(
    <SuggestionsSetupHint onOpenMarketplace={onOpenMarketplace} onFinished={onFinished} {...props} />,
  );
  return { onOpenMarketplace, onFinished, ...view };
};

beforeEach(() => {
  window.localStorage.clear();
  clearFeaturedSuggestionSources();
  hydration.done = true;
  hydration.listeners = [];
  api.fetchSuggestions.mockResolvedValue(snapshot([]));
  api.discoverPlugins.mockResolvedValue({ kind: "ok", results: [github] });
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.clearAllMocks();
});

describe("first-run hint", () => {
  it("names the featured source, and opens the sheet", async () => {
    renderHint();
    const hint = await screen.findByTestId("suggestions-hint");
    expect(hint.textContent).toContain("based on your GitHub issues and PRs?");
    await waitFor(() => expect(vi.mocked(reportFeatureUse).mock.calls).toEqual([["suggest_tip_shown"]]));
    fireEvent.click(screen.getByTestId("suggestions-hint-open"));
    expect(screen.getByTestId("suggestions-setup-sheet")).toBeTruthy();
    expect(vi.mocked(reportFeatureUse).mock.calls).toEqual([
      ["suggest_tip_shown"],
      ["suggest_tip_clicked"],
      ["suggest_setup_opened"],
    ]);
    expect(screen.getByText("Install 1 plugin")).toBeTruthy();
    expect(screen.getByTestId(`suggestions-setup-option-${github.slug}`).textContent).toContain("GitHub");
  });

  it.each([
    ["a provider is installed", () => snapshot([provider()])],
    ["the homepage section is off", () => snapshot([], { homepage: false })],
  ])("stays away, without touching GitHub discovery, when %s", async (_name, snap) => {
    api.fetchSuggestions.mockResolvedValue(snap());
    renderHint();
    await waitFor(() => expect(api.fetchSuggestions).toHaveBeenCalled());
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
    expect(api.discoverPlugins).not.toHaveBeenCalled();
  });

  it("only offers featured providers that declare suggestions, else renders the fallback", async () => {
    api.discoverPlugins.mockResolvedValue({
      kind: "ok",
      results: [
        { ...github, suggestions: false },
        { ...github, slug: "x/y", badge: "unvetted" },
      ],
    });
    renderHint({ fallback: <span>no-sources</span> });
    expect(await screen.findByText("no-sources")).toBeTruthy();
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
  });

  it("persists the dismissal through the synced key", async () => {
    renderHint();
    fireEvent.click(await screen.findByTestId("suggestions-hint-dismiss"));
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
    expect(safeGetItem("aoe-suggestions-hint-dismissed")).toBe("1");
    expect(reportFeatureUse).toHaveBeenCalledWith("suggest_tip_dismissed");
  });

  it("waits for hydration before reading the dismissal, so another Device's dismissal wins", async () => {
    hydration.done = false;
    renderHint();
    expect(api.fetchSuggestions).not.toHaveBeenCalled();
    window.localStorage.setItem("aoe-suggestions-hint-dismissed", "1");
    act(() => hydration.listeners.forEach((l) => l()));
    await act(async () => {});
    expect(api.fetchSuggestions).not.toHaveBeenCalled();
    expect(api.discoverPlugins).not.toHaveBeenCalled();
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
  });

  it("shows after hydration when nothing was dismissed", async () => {
    hydration.done = false;
    renderHint();
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
    act(() => hydration.listeners.forEach((l) => l()));
    expect(await screen.findByTestId("suggestions-hint")).toBeTruthy();
  });

  it("draws the dismiss button with the shared X icon, named for assistive tech", async () => {
    renderHint();
    const dismiss = await screen.findByTestId("suggestions-hint-dismiss");
    expect(dismiss.querySelector("svg")).not.toBeNull();
    expect(dismiss.textContent).toBe("");
    expect(dismiss.getAttribute("aria-label")).toBe("Don't show again");
    expect(dismiss.getAttribute("title")).toBe("Don't show again");
  });

  it("looks sources up once per page load, shared across mounts", async () => {
    const first = renderHint();
    await screen.findByTestId("suggestions-hint");
    first.unmount();
    renderHint();
    await screen.findByTestId("suggestions-hint");
    expect(api.discoverPlugins).toHaveBeenCalledTimes(1);
  });

  it("uses the caller's provider knowledge instead of fetching the snapshot", async () => {
    renderHint({ noProvider: true, ignoreDismissed: true });
    await screen.findByTestId("suggestions-hint");
    expect(api.fetchSuggestions).not.toHaveBeenCalled();
  });

  it("shows a banner when discovery fails and recovers on retry", async () => {
    api.discoverPlugins.mockResolvedValueOnce({
      kind: "error",
      message:
        "GitHub API rate limit exceeded.\nWait for the limit to reset (see the X-RateLimit-Reset header) and retry.",
    });
    renderHint();
    const banner = await screen.findByTestId("suggestions-hint-error");
    expect(banner.textContent).toContain("GitHub is rate limiting requests. Try again in a few minutes.");
    expect(banner.textContent).not.toContain("X-RateLimit");
    fireEvent.click(screen.getByText("Try again"));
    expect(await screen.findByTestId("suggestions-hint")).toBeTruthy();
  });

  it("says what a failed lookup means, and keeps the raw reason of an unknown one in the tooltip", async () => {
    api.discoverPlugins.mockResolvedValueOnce({ kind: "error", message: "Network error." });
    const first = renderHint();
    expect((await screen.findByTestId("suggestions-hint-error")).textContent).toContain(
      "Couldn't reach GitHub. Check your connection and try again.",
    );
    first.unmount();

    api.discoverPlugins.mockResolvedValueOnce({ kind: "error", message: "GitHub API returned HTTP 500: boom" });
    renderHint();
    const banner = await screen.findByTestId("suggestions-hint-error");
    expect(banner.textContent).toContain("Couldn't look up suggestion sources.");
    expect(banner.textContent).not.toContain("boom");
    expect(banner.querySelector("[title]")?.getAttribute("title")).toBe("GitHub API returned HTTP 500: boom");
  });
});

describe("setup sheet", () => {
  const openSheet = async (props = {}) => {
    const handlers = renderHint(props);
    fireEvent.click(await screen.findByTestId("suggestions-hint-open"));
    return handlers;
  };
  const approveInstall = async () => {
    fireEvent.click(screen.getByTestId("suggestions-setup-install"));
    fireEvent.click(await screen.findByText("approve-consent"));
  };
  // The plugin id, which is also its provider id: "gh:agent-of-empires/plugin-github" is "github".
  const consent = (source: string) => ({
    kind: "ok",
    consent: { source, id: source.split("plugin-")[1], fingerprint: `f-${source}` },
  });

  beforeEach(() => {
    api.previewPluginInstall.mockImplementation(async (source: string) => consent(source));
    api.startPluginInstall.mockResolvedValue({ kind: "ok", jobId: "j1" });
    api.runSuggestionChecks.mockResolvedValue({ ok: true, data: undefined });
    api.refreshSuggestions.mockResolvedValue({ ok: true, data: undefined });
  });

  it("takes focus on open, keeps Tab inside, and hands focus back on close", async () => {
    renderHint();
    const opener = await screen.findByTestId("suggestions-hint-open");
    opener.focus();
    fireEvent.click(opener);
    const sheet = screen.getByTestId("suggestions-setup-sheet");
    expect(sheet.contains(document.activeElement)).toBe(true);
    const stops = tabStops(sheet);
    expect(stops.length).toBeGreaterThan(1);
    const [first, last] = [stops[0], stops[stops.length - 1]];
    last.focus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
    fireEvent.click(screen.getByTestId("suggestions-setup-close"));
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("opens the Marketplace from the last row", async () => {
    const { onOpenMarketplace } = await openSheet();
    fireEvent.click(screen.getByTestId("suggestions-setup-marketplace"));
    expect(onOpenMarketplace).toHaveBeenCalled();
    expect(screen.queryByTestId("suggestions-setup-sheet")).toBeNull();
  });

  it("installs every checked plugin in turn", async () => {
    api.discoverPlugins.mockResolvedValue({ kind: "ok", results: [github, linear] });
    await openSheet();
    await approveInstall();
    expect(api.previewPluginInstall).toHaveBeenCalledWith("gh:agent-of-empires/plugin-github");
    fireEvent.click(await screen.findByText("close-job"));
    await waitFor(() => expect(api.previewPluginInstall).toHaveBeenCalledWith("gh:agent-of-empires/plugin-linear"));
    expect(screen.queryByTestId("suggestions-setup-checks")).toBeNull();
  });

  it("stops the queue on a failed install job and leaves Install retryable", async () => {
    api.discoverPlugins.mockResolvedValue({ kind: "ok", results: [github, linear] });
    await openSheet();
    await approveInstall();
    fireEvent.click(await screen.findByText("fail-job"));
    await waitFor(() => expect(screen.getByTestId("suggestions-setup-install")).toHaveProperty("disabled", false));
    expect(api.previewPluginInstall).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("suggestions-setup-checks")).toBeNull();
  });

  it("does not install a plugin again on retry after a later one failed", async () => {
    api.discoverPlugins.mockResolvedValue({ kind: "ok", results: [github, linear] });
    await openSheet();
    await approveInstall();
    fireEvent.click(await screen.findByText("close-job"));
    fireEvent.click(await screen.findByText("approve-consent"));
    fireEvent.click(await screen.findByText("fail-job"));
    await waitFor(() => expect(screen.getByTestId("suggestions-setup-install")).toHaveProperty("disabled", false));
    const box = (slug: string) =>
      within(screen.getByTestId(`suggestions-setup-option-${slug}`)).getByRole("checkbox") as HTMLInputElement;
    expect(box(github.slug).checked).toBe(false);
    expect(box(linear.slug).checked).toBe(true);
    api.previewPluginInstall.mockClear();
    fireEvent.click(screen.getByTestId("suggestions-setup-install"));
    await waitFor(() => expect(api.previewPluginInstall).toHaveBeenCalledTimes(1));
    expect(api.previewPluginInstall).toHaveBeenCalledWith("gh:agent-of-empires/plugin-linear");
  });

  it("ignores Escape while an install preview runs, and closes as soon as the failure shows", async () => {
    let finish!: (value: { kind: "error"; message: string }) => void;
    api.previewPluginInstall.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
    await openSheet();
    fireEvent.click(screen.getByTestId("suggestions-setup-install"));
    await waitFor(() => expect(screen.getByTestId("suggestions-setup-close")).toHaveProperty("disabled", true));
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.getByTestId("suggestions-setup-sheet")).toBeTruthy();

    finish({ kind: "error", message: "rate limit" });
    await waitFor(() => {
      expect(screen.getByTestId("suggestions-setup-error").textContent).toContain("rate limit");
      expect(screen.getByTestId("suggestions-setup-close")).toHaveProperty("disabled", false);
      fireEvent.keyDown(window, { key: "Escape" });
    });
    expect(screen.queryByTestId("suggestions-setup-sheet")).toBeNull();
  });

  it("unlocks the sheet when an install preview fails", async () => {
    api.previewPluginInstall.mockResolvedValueOnce({ kind: "error", message: "rate limit" });
    await openSheet();
    fireEvent.click(screen.getByTestId("suggestions-setup-install"));
    await waitFor(() => expect(screen.getByTestId("suggestions-setup-close")).not.toHaveProperty("disabled", true));
    expect(screen.getByTestId("suggestions-setup-install")).toHaveProperty("disabled", false);
  });

  it("shows a failed check with its fix, stops polling, and re-runs on Check again", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { onFinished } = await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(
      snapshot([
        provider({
          status: "pending",
          checks: [
            check("cli", "ok"),
            check("auth", "fail", { fix: "Run gh auth login where the Daemon runs." }),
            check("repos", "ok"),
          ],
        }),
      ]),
    );
    fireEvent.click(await screen.findByText("close-job"));

    const auth = await screen.findByTestId("suggestions-setup-check-auth");
    expect(auth.textContent).toContain("Run gh auth login where the Daemon runs.");
    expect(screen.getByTestId("suggestions-setup-check-repos").dataset.status).toBe("not-run");

    const calls = api.fetchSuggestions.mock.calls.length;
    await act(() => vi.advanceTimersByTimeAsync(6000));
    expect(api.fetchSuggestions).toHaveBeenCalledTimes(calls);

    fireEvent.click(screen.getByTestId("suggestions-setup-recheck"));
    await waitFor(() => expect(api.runSuggestionChecks).toHaveBeenCalled());
    await waitFor(() => expect(api.fetchSuggestions.mock.calls.length).toBeGreaterThan(calls));
    fireEvent.click(screen.getByTestId("suggestions-setup-later"));
    expect(reportFeatureUse).toHaveBeenCalledWith("suggest_setup_later");
    expect(reportFeatureUse).not.toHaveBeenCalledWith("suggest_setup_finished");
    expect(onFinished).toHaveBeenCalled();
  });

  it("reports a failed Check again request", async () => {
    await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(
      snapshot([provider({ status: "pending", checks: [check("auth", "fail", { fix: "Log in." })] })]),
    );
    fireEvent.click(await screen.findByText("close-job"));
    await screen.findByTestId("suggestions-setup-check-auth");
    api.runSuggestionChecks.mockResolvedValue({ ok: false, error: "daemon busy", stale: false });
    fireEvent.click(screen.getByTestId("suggestions-setup-recheck"));
    expect((await screen.findByTestId("suggestions-setup-recheck-error")).textContent).toContain("daemon busy");
  });

  it("stops polling with an error and a Retry when the snapshot cannot be loaded", async () => {
    await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(null);
    fireEvent.click(await screen.findByText("close-job"));
    expect((await screen.findByTestId("suggestions-setup-load-error")).textContent).toContain(
      "Could not load suggestions",
    );
    expect(screen.queryByTestId("suggestions-setup-waiting")).toBeNull();
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ checks: [check("a", "ok")] })]));
    fireEvent.click(screen.getByTestId("suggestions-setup-retry"));
    await waitFor(() => expect(screen.queryByTestId("suggestions-setup-load-error")).toBeNull());
  });

  it("draws a provider's fetch error as a failed row, and does not call it done", async () => {
    await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(
      snapshot([provider({ status: "error", error: "rate limit exceeded", checks: [check("cli", "ok")] })]),
    );
    fireEvent.click(await screen.findByText("close-job"));

    const row = await screen.findByTestId("suggestions-setup-check-github-fetch");
    expect(row.textContent).toContain("rate limit exceeded");
    expect(screen.queryByTestId("suggestions-setup-show")).toBeNull();
    fireEvent.click(screen.getByTestId("suggestions-setup-recheck"));
    await waitFor(() => expect(api.refreshSuggestions).toHaveBeenCalled());
  });

  it("finishes on 'Suggestions are on' once the provider has fetched and every check passes", async () => {
    const { onFinished } = await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ checks: [check("cli", "ok")] })]));
    fireEvent.click(await screen.findByText("close-job"));

    fireEvent.click(await screen.findByTestId("suggestions-setup-show"));
    expect(reportFeatureUse).toHaveBeenCalledWith("suggest_setup_finished");
    expect(reportFeatureUse).not.toHaveBeenCalledWith("suggest_setup_later");
    expect(onFinished).toHaveBeenCalled();
  });

  it("turns on the providers it installed, then finishes once they report", async () => {
    await openSheet();
    await approveInstall();
    api.updateSuggestionPrefs.mockImplementation(async () => {
      api.fetchSuggestions.mockResolvedValue(snapshot([provider({ checks: [check("cli", "ok")] })]));
      return { ok: true, data: undefined };
    });
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ status: "pending", enabled: false })]));
    fireEvent.click(await screen.findByText("close-job"));

    expect(await screen.findByTestId("suggestions-setup-show", {}, { timeout: 4000 })).toBeTruthy();
    expect(api.updateSuggestionPrefs).toHaveBeenCalledTimes(1);
    expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ provider_enabled: { github: true } });
  });

  it("leaves a provider it did not install off, and does not wait on it", async () => {
    await openSheet();
    await approveInstall();
    const linear = provider({ id: "linear", name: "Linear", status: "pending", enabled: false });
    api.updateSuggestionPrefs.mockImplementation(async () => {
      api.fetchSuggestions.mockResolvedValue(snapshot([provider({ checks: [check("cli", "ok")] }), linear]));
      return { ok: true, data: undefined };
    });
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ status: "pending", enabled: false }), linear]));
    fireEvent.click(await screen.findByText("close-job"));

    expect(await screen.findByTestId("suggestions-setup-show", {}, { timeout: 4000 })).toBeTruthy();
    expect(api.updateSuggestionPrefs).toHaveBeenCalledTimes(1);
    expect(api.updateSuggestionPrefs).toHaveBeenCalledWith({ provider_enabled: { github: true } });
  });

  it("says when turning the installed provider on fails, and Retry tries again", async () => {
    await openSheet();
    await approveInstall();
    api.updateSuggestionPrefs.mockResolvedValue({ ok: false, error: "read-only", stale: false });
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ status: "pending", enabled: false })]));
    fireEvent.click(await screen.findByText("close-job"));

    expect((await screen.findByTestId("suggestions-setup-enable-error")).textContent).toBe(
      "Couldn't turn on GitHub: read-only",
    );
    expect(screen.queryByTestId("suggestions-setup-waiting")).toBeNull();
    api.updateSuggestionPrefs.mockResolvedValue({ ok: true, data: undefined });
    fireEvent.click(screen.getByTestId("suggestions-setup-retry"));
    await waitFor(() => expect(screen.queryByTestId("suggestions-setup-enable-error")).toBeNull());
    expect(api.updateSuggestionPrefs).toHaveBeenCalledTimes(2);
  });

  it("treats closing after the install as finishing, so the hint stops offering it", async () => {
    const { onFinished } = await openSheet();
    await approveInstall();
    api.fetchSuggestions.mockResolvedValue(snapshot([provider({ status: "pending", checks: [check("cli", "ok")] })]));
    fireEvent.click(await screen.findByText("close-job"));
    await screen.findByTestId("suggestions-setup-checks");

    fireEvent.click(screen.getByTestId("suggestions-setup-close"));
    expect(onFinished).toHaveBeenCalled();
    expect(screen.queryByTestId("suggestions-hint")).toBeNull();
  });

  it("handles an empty featured list without an install action", () => {
    render(<SuggestionsSetupSheet sources={[]} onClose={vi.fn()} onFinished={vi.fn()} onOpenMarketplace={vi.fn()} />);
    expect(screen.getByTestId("suggestions-setup-empty")).toBeTruthy();
    expect((screen.getByTestId("suggestions-setup-install") as HTMLButtonElement).disabled).toBe(true);
  });
});
