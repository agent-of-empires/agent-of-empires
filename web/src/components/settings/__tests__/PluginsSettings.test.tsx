// @vitest-environment jsdom

import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { useState } from "react";
import { act, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";

import type {
  CachedPluginUpdates,
  PluginInstallPreviewResult,
  PluginJobResult,
  PluginListResponse,
  PluginUpdateChangelog,
  PluginUpdatePreviewResult,
  PluginUpdateStatus,
  PluginView,
} from "../../../lib/api";

const api = vi.hoisted(() => ({
  fetchPlugins: vi.fn(),
  setPluginEnabled: vi.fn(),
  fetchPluginUpdates: vi.fn(),
  fetchCachedPluginUpdates: vi.fn(),
  discoverPlugins: vi.fn(),
  fetchPluginDetails: vi.fn(),
  previewPluginUpdate: vi.fn(),
  applyPluginUpdate: vi.fn(),
  dismissPluginUpdate: vi.fn(),
  previewPluginInstall: vi.fn(),
  startPluginInstall: vi.fn(),
  startPluginUninstall: vi.fn(),
  fetchPluginJob: vi.fn(),
}));
const reportInfo = vi.hoisted(() => vi.fn());
vi.mock("../../../lib/api", () => api);
vi.mock("../../../lib/toastBus", () => ({ reportInfo }));

import { PLUGIN_UPDATES_CHANGED } from "../../../hooks/usePluginUpdateNotice";
import { noteDaemonChanged, setServerDown } from "../../../lib/connectionState";
import { PluginsSettings } from "../PluginsSettings";
import { usePluginList, usePluginUpdates } from "../pluginFlows";

const changelog = (over: Partial<PluginUpdateChangelog> = {}): PluginUpdateChangelog => ({
  entries: [],
  truncated: false,
  unavailable_reason: null,
  more_url: null,
  ...over,
});

const STATUS: PluginView = {
  id: "aoe.status",
  name: "Agent Status Detection",
  version: "1.1.0",
  description: "Detects agent session status.",
  enabled: true,
  builtin: true,
  validation: "builtin",
  source: null,
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
  revision: null,
  installation_id: null,
} as PluginView;
const EXAMPLE: PluginView = {
  ...STATUS,
  id: "example.plugin",
  name: "Example",
  version: "0.1.0",
  description: "A community plugin.",
  enabled: false,
  builtin: false,
  validation: "community",
  source: "gh:example/plugin",
  revision: "abc1234",
  installation_id: "example-install-1",
  capabilities: ["net"],
  ui_contributions: [
    { slot: "status-bar", id: "s" },
    { slot: "row-badge", id: "b" },
  ],
};

const list = (plugins: PluginView[] = [STATUS, EXAMPLE]): PluginListResponse => ({ plugins, load_errors: [] });

const jobResult = (state: "succeeded", tail: string): PluginJobResult =>
  ({
    kind: "ok",
    job: {
      job: {
        id: "job1",
        kind: "uninstall",
        target: "example.plugin",
        status: { state },
        started_at: 0,
        finished_at: 1,
      },
      log: { path: "/daemon/plugin-jobs/job1.log", exists: true, tail, lines_returned: 1, truncated: false },
    },
  }) as PluginJobResult;

const manifest = (over: Record<string, unknown> = {}) => ({
  id: "acme.widget",
  name: "Widget",
  version: "2.3.0",
  description: "A widget plugin.",
  api_version: 4,
  capabilities: ["net"],
  ui_contributions: [{ slot: "status-bar", id: "s" }],
  screenshots: [],
  ...over,
});

const details = (over: Record<string, unknown> = {}) =>
  api.fetchPluginDetails.mockResolvedValue({
    kind: "ok",
    detail: { source: "gh:acme/widget", manifest: manifest(), manifest_error: null, release_tags: [], ...over },
  });

const WIDGET = {
  slug: "gh:acme/widget",
  html_url: "https://github.com/acme/widget",
  description: "A widget plugin.",
  stars: 42,
  badge: "unvetted",
  suggestions: false,
  install_command: "aoe plugin install gh:acme/widget",
};

beforeEach(() => {
  localStorage.clear();
  Object.values(api).forEach((fn) => fn.mockReset());
  reportInfo.mockReset();
  api.fetchPlugins.mockResolvedValue(list());
  api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", updates: [] });
  api.fetchCachedPluginUpdates.mockResolvedValue(null);
  api.discoverPlugins.mockResolvedValue({ kind: "ok", results: [WIDGET] });
  api.fetchPluginDetails.mockResolvedValue({
    kind: "ok",
    detail: { source: "gh:example/plugin", manifest: null, manifest_error: null, release_tags: [] },
  });
  api.applyPluginUpdate.mockResolvedValue({ kind: "ok", jobId: "job1" });
  api.startPluginInstall.mockResolvedValue({ kind: "ok", jobId: "job1" });
  api.startPluginUninstall.mockResolvedValue({ kind: "ok", jobId: "job1" });
  api.fetchPluginJob.mockResolvedValue(jobResult("succeeded", "done"));
});

const click = async (testId: string) => fireEvent.click(await screen.findByTestId(testId));

const onPluginsChanged = vi.fn();
const onClosePlugin = vi.fn();

/** The Plugins page as Settings hosts it, with the open plugin in state in place of the URL. */
function Host({ initial, settings, readOnly }: { initial: string | null; settings?: string; readOnly?: boolean }) {
  const [open, setOpen] = useState(initial);
  return (
    <PluginsSettings
      list={usePluginList()}
      pluginId={open}
      onOpenPlugin={(p) => setOpen(p.id)}
      onClosePlugin={() => {
        onClosePlugin();
        setOpen(null);
      }}
      onPluginsChanged={onPluginsChanged}
      readOnly={readOnly}
      renderSettings={(id) => (settings ? <p>{`${settings} of ${id}`}</p> : null)}
    />
  );
}

function renderWith(plugins?: PluginView[], open: string | null = null, settings?: string, readOnly = false) {
  if (plugins) api.fetchPlugins.mockResolvedValue(list(plugins));
  return render(<Host initial={open} settings={settings} readOnly={readOnly} />);
}

describe("installed plugins", () => {
  it("shows a needs-approval state for an ungranted plugin", async () => {
    renderWith([{ ...EXAMPLE, capabilities: ["net", "fs.read"], granted: false, needs_reapproval: true }], EXAMPLE.id);
    await screen.findByTestId("plugin-needs-approval-example.plugin");
    expect(screen.getByText(/net, fs\.read/)).toBeTruthy();
    expect(screen.getByText(/not granted/)).toBeTruthy();
    expect(screen.getByText("Approve Example to see its settings.")).toBeTruthy();
  });

  it("a list that failed to load can be read again", async () => {
    api.fetchPlugins.mockResolvedValueOnce(null);
    renderWith();
    const retry = await screen.findByRole("button", { name: "Retry" });
    // A check needs the list to know which installation each result is for.
    expect((screen.getByTestId("plugins-check-updates") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(retry);
    await screen.findByTestId("plugin-aoe.status");
    expect(screen.queryByText("Failed to load plugins.")).toBeNull();
  });

  it("read-only (CityHall) offers no Check for updates, Marketplace or ⋯", async () => {
    renderWith(undefined, null, undefined, true);
    await screen.findByTestId("plugin-example.plugin");
    expect(screen.queryByTestId("plugins-check-updates")).toBeNull();
    expect(screen.queryByRole("tab")).toBeNull();
    expect(screen.queryByRole("button", { name: "More for Example" })).toBeNull();
  });

  it("a read still on its way when a toggle lands does not bring back the old list", async () => {
    api.fetchPlugins.mockResolvedValueOnce(list([EXAMPLE]));
    const { result } = renderHook(() => usePluginList());
    await waitFor(() => expect(result.current.data).not.toBeNull());
    const old = Promise.withResolvers<PluginListResponse>();
    api.fetchPlugins.mockReturnValueOnce(old.promise);
    let read: Promise<unknown> = Promise.resolve();
    act(() => void (read = result.current.reload()));
    act(() => result.current.setData(list([{ ...EXAMPLE, enabled: true }])));
    await act(async () => {
      old.resolve(list([EXAMPLE]));
      await read;
    });
    expect(result.current.data?.plugins[0].enabled).toBe(true);
  });

  it("reloads the installed list on Daemon replacement and drops an older inflight read", async () => {
    const old = Promise.withResolvers<PluginListResponse>();
    api.fetchPlugins.mockReturnValueOnce(old.promise);
    const { result } = renderHook(() => usePluginList());
    await waitFor(() => expect(api.fetchPlugins).toHaveBeenCalledTimes(1));
    const reinstalled = { ...EXAMPLE, installation_id: "example-install-2" };
    api.fetchPlugins.mockResolvedValue(list([reinstalled]));
    await act(async () => noteDaemonChanged());
    await waitFor(() => expect(result.current.data?.plugins[0].installation_id).toBe(reinstalled.installation_id));
    await act(async () => old.resolve(list([EXAMPLE])));
    expect(result.current.data?.plugins).toEqual([reinstalled]);
  });

  it("keeps the installed rows through a disconnect and reads them again after it", async () => {
    api.fetchPlugins.mockResolvedValue(list([EXAMPLE]));
    const { result } = renderHook(() => usePluginList());
    await waitFor(() => expect(result.current.data).not.toBeNull());
    act(() => setServerDown(true));
    expect(result.current.data?.plugins).toEqual([EXAMPLE]);
    const enabled = { ...EXAMPLE, enabled: true };
    api.fetchPlugins.mockResolvedValue(list([enabled]));
    await act(async () => setServerDown(false));
    await waitFor(() => expect(result.current.data?.plugins).toEqual([enabled]));
  });

  it("a row opens the plugin's own page with only its settings", async () => {
    renderWith([STATUS, { ...EXAMPLE, enabled: true }], null, "Settings");
    await click("plugin-open-example.plugin");
    expect(screen.getByText("Settings of example.plugin")).toBeTruthy();
    expect(screen.queryByTestId("plugin-aoe.status")).toBeNull();
  });

  it("turning a plugin on from its page asks for the settings it brings", async () => {
    onPluginsChanged.mockReset();
    renderWith([EXAMPLE], EXAMPLE.id);
    await screen.findByText("Turn Example on to see its settings.");
    api.setPluginEnabled.mockResolvedValue({ kind: "ok", data: list([{ ...EXAMPLE, enabled: true }]) });
    fireEvent.click(screen.getByLabelText("Enable Example"));
    await screen.findByText("Example has no settings.");
    expect(onPluginsChanged).toHaveBeenCalledTimes(1);
  });

  it("says so when the address names a plugin that isn't installed", async () => {
    renderWith([STATUS], "acme.gone");
    fireEvent.click(await screen.findByRole("button", { name: "All plugins" }));
    expect(screen.getByTestId("plugin-aoe.status")).toBeTruthy();
  });

  it("disabling the Web dashboard plugin asks first; only Turn off sends the request", async () => {
    const web = { ...STATUS, id: "aoe.web", name: "Web Dashboard" };
    renderWith([web]);
    const toggle = await screen.findByLabelText("Enable Web Dashboard");
    const on = () => toggle.getAttribute("aria-checked") === "true";
    const dismissals: Array<[string, () => void]> = [
      ["Cancel", () => fireEvent.click(screen.getByRole("button", { name: "Cancel" }))],
      ["Escape", () => fireEvent.keyDown(document, { key: "Escape" })],
      ["backdrop", () => fireEvent.click(screen.getByTestId("web-dashboard-off-dialog"))],
    ];
    for (const [how, dismiss] of dismissals) {
      fireEvent.click(toggle);
      const dialog = await screen.findByRole("dialog", { name: "Turn off the Web dashboard?" });
      expect(dialog.textContent, how).toContain("won't start until you turn it back on");
      dismiss();
      await waitFor(() => expect(screen.queryByTestId("web-dashboard-off-dialog"), how).toBeNull());
      expect(on(), how).toBe(true);
    }
    expect(api.setPluginEnabled).not.toHaveBeenCalled();

    api.setPluginEnabled.mockResolvedValue({ kind: "ok", data: list([{ ...web, enabled: false }]) });
    fireEvent.click(toggle);
    fireEvent.click(await screen.findByTestId("web-dashboard-off-confirm"));
    await waitFor(() => expect(on()).toBe(false));
    expect(api.setPluginEnabled).toHaveBeenCalledTimes(1);
    expect(api.setPluginEnabled).toHaveBeenLastCalledWith("aoe.web", false);
    expect(screen.queryByTestId("web-dashboard-off-dialog")).toBeNull();
    expect(reportInfo).not.toHaveBeenCalled();

    // Turning it back on needs no confirm.
    api.setPluginEnabled.mockResolvedValue({ kind: "ok", data: list([web]) });
    fireEvent.click(toggle);
    await waitFor(() => expect(on()).toBe(true));
    expect(api.setPluginEnabled).toHaveBeenLastCalledWith("aoe.web", true);
  });
});

describe("detail modal", () => {
  it("opens from a discovery result with version and release tags", async () => {
    details({ release_tags: ["v2.3.0", "v2.2.0"] });
    renderWith();
    await click("plugins-tab-marketplace");
    await click("plugins-discover");
    await click("plugins-discover-open-gh:acme/widget");
    await waitFor(() => expect(api.fetchPluginDetails).toHaveBeenCalledWith("gh:acme/widget"));
    const modal = await screen.findByTestId("plugin-detail-modal");
    expect(modal.textContent).toContain("v2.3.0");
    expect(modal.textContent).toContain("net");
    expect((await screen.findByTestId("plugin-detail-versions")).textContent).toContain("v2.2.0");
    expect(screen.queryByTestId("plugin-detail-screenshots")).toBeNull();
  });
});

describe("updates", () => {
  const verdict = (plugin: PluginView, over: Partial<PluginUpdateStatus> = {}): PluginUpdateStatus => ({
    id: plugin.id,
    source: plugin.source!,
    installation_id: plugin.installation_id,
    current: plugin.revision!,
    available: "2",
    needs_update: true,
    error: null,
    ...over,
  });
  const cache = (updates: PluginUpdateStatus[] = [], checked_at: string | null = null): CachedPluginUpdates => ({
    updates,
    pending: [],
    checked_at,
  });
  const outdated = (status: Partial<PluginUpdateStatus>) =>
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      updates: [
        {
          id: "example.plugin",
          source: "gh:example/plugin",
          installation_id: EXAMPLE.installation_id,
          current: "abc1234",
          available: "def5678",
          needs_update: true,
          error: null,
          ...status,
        },
      ],
    });
  const consentPreview = (over: Record<string, unknown> = {}): PluginUpdatePreviewResult =>
    ({
      kind: "ok",
      preview: {
        kind: "consent_required",
        dismissed: false,
        consent: {
          id: "example.plugin",
          from_version: "0.1.0",
          to_version: "0.2.0",
          notice_version: "0.2.0",
          notice_source: "gh:example/plugin",
          prior_capabilities: ["net"],
          new_capabilities: ["net", "fs.read"],
          added_capabilities: ["fs.read"],
          removed_capabilities: [],
          ui: [],
          build_steps: ["sh build.sh"],
          agent_integrations: [{ tool: "session-agent", command: "TOKEN=local agent --flag" }],
          runtime_change: null,
          trust_downgrade: false,
          replaced_files: [],
          fingerprint: "treeB||community",
          stays_active_if_declined: true,
          changelog: changelog({
            entries: [{ kind: "release", tag: "v0.2.0", body: "Added a thing.", published_at: null }],
          }),
          ...over,
        },
      },
    }) as PluginUpdatePreviewResult;
  const safePreview = (log = changelog()): PluginUpdatePreviewResult => ({
    kind: "ok",
    preview: { kind: "safe_update", to_version: "0.2.0", fingerprint: "treeC||community", changelog: log },
  });

  async function openReview(preview: PluginUpdatePreviewResult | { kind: "error"; message: string }) {
    outdated({});
    api.previewPluginUpdate.mockResolvedValue(preview);
    renderWith();
    await click("plugins-check-updates");
    await click("plugin-update-example.plugin");
  }

  it("a consent-required update discloses the new access and changelog, then applies pinned to its fingerprint", async () => {
    await openReview(consentPreview());
    await waitFor(() => expect(api.previewPluginUpdate).toHaveBeenCalledWith("example.plugin"));
    expect((await screen.findByTestId("plugin-update-added-caps")).textContent).toContain("fs.read");
    expect(screen.getByTestId("plugin-update-build-steps").textContent).toContain("sh build.sh");
    expect(screen.getByTestId("plugin-update-agent-integrations").textContent).toContain(
      "session-agent: TOKEN=local agent --flag",
    );
    expect(screen.getByTestId("plugin-update-changelog").textContent).toContain("v0.2.0");
    await click("plugin-update-approve");
    await waitFor(() => expect(api.applyPluginUpdate).toHaveBeenCalledWith("example.plugin", "treeB||community"));
    await waitFor(() => expect(screen.queryByTestId("plugin-update-consent-modal")).toBeNull());
    await screen.findByTestId("plugin-job-modal");
  });
  it("discloses plugin agent commands when they are the only update access", async () => {
    await openReview(
      consentPreview({
        prior_capabilities: [],
        new_capabilities: [],
        added_capabilities: [],
        removed_capabilities: [],
        ui: [],
        build_steps: [],
        agent_integrations: [{ tool: "session-agent", command: "TOKEN=local agent --flag" }],
      }),
    );
    expect((await screen.findByTestId("plugin-update-agent-integrations")).textContent).toContain(
      "session-agent: TOKEN=local agent --flag",
    );
  });

  it("renders removed caps, runtime change, trust downgrade, edited files, and an empty changelog", async () => {
    await openReview(
      consentPreview({
        added_capabilities: [],
        removed_capabilities: ["fs.read"],
        ui: [{ slot: "status-bar", id: "s" }],
        build_steps: [],
        runtime_change: "the worker is now a downloaded release binary",
        trust_downgrade: true,
        replaced_files: ["bin/worker"],
        changelog: changelog(),
      }),
    );
    expect((await screen.findByTestId("plugin-update-runtime-change")).textContent).toContain("release binary");
    await screen.findByTestId("plugin-update-trust-downgrade");
    expect((await screen.findByTestId("plugin-update-replaced-files")).textContent).toContain("bin/worker");
    await screen.findByTestId("plugin-update-changelog-empty");
  });

  it.each([
    [{ kind: "ok" }, false],
    [{ kind: "error", message: "Dashboard is read-only." }, true],
  ])("declining with %j never applies; a failure keeps the modal and badge", async (result, failed) => {
    api.dismissPluginUpdate.mockResolvedValue(result);
    await openReview(consentPreview());
    await click("plugin-update-decline");
    await waitFor(() =>
      expect(api.dismissPluginUpdate).toHaveBeenCalledWith(
        "example.plugin",
        "treeB||community",
        "0.2.0",
        "gh:example/plugin",
      ),
    );
    expect(api.applyPluginUpdate).not.toHaveBeenCalled();
    if (failed) {
      expect((await screen.findByTestId("plugin-update-consent-error")).textContent).toContain("read-only");
      expect(screen.getByTestId("plugin-update-consent-modal")).toBeTruthy();
      await screen.findByTestId("plugin-update-example.plugin");
    } else {
      await waitFor(() => expect(screen.queryByTestId("plugin-update-consent-modal")).toBeNull());
    }
  });

  it("lists your plugins apart from built-in ones, with the Daemon's last check", async () => {
    const update = {
      id: "example.plugin",
      source: "gh:example/plugin",
      installation_id: EXAMPLE.installation_id,
      current: "abc1234",
      available: "def5678",
    };
    api.fetchCachedPluginUpdates.mockResolvedValue(
      cache([{ ...update, needs_update: true, error: null, checked_at: new Date().toISOString() }]),
    );
    renderWith();
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to def5678");
    const yours = screen.getByTestId("plugins-yours");
    expect(yours.textContent).toContain("1 update available");
    const builtIn = screen.getByTestId("plugins-built-in");
    expect(within(builtIn).getByTestId("plugin-aoe.status").textContent).not.toContain(STATUS.version);
    expect(screen.getByText("Checked just now")).toBeTruthy();
    expect(api.fetchPluginUpdates).not.toHaveBeenCalled();
  });

  it("updates or clears the check time as checked rows are removed while the cache refresh is pending", async () => {
    const other = { ...EXAMPLE, id: "other.plugin", source: "gh:example/other", installation_id: "other-install-1" };
    const clock = vi.spyOn(Date, "now").mockReturnValue(Date.parse("2026-12-01T12:00:00Z"));
    onTestFinished(() => void clock.mockRestore());
    const older = verdict(EXAMPLE, { checked_at: "2026-12-01T09:30:00Z" });
    const newer = verdict(other, { available: null, needs_update: false, checked_at: "2026-12-01T11:30:00Z" });
    api.fetchCachedPluginUpdates.mockResolvedValue(cache([newer, older], older.checked_at));
    const props = {
      pluginId: null,
      onOpenPlugin: vi.fn(),
      onClosePlugin: vi.fn(),
      onPluginsChanged: vi.fn(),
    };
    const pluginList = {
      data: list([EXAMPLE, other]),
      setData: vi.fn(),
      error: null,
      setError: vi.fn(),
      reload: vi.fn(),
    };
    const { rerender } = render(<PluginsSettings {...props} list={pluginList} />);
    await screen.findByText("Checked 2h ago");

    const pending = Promise.withResolvers<CachedPluginUpdates>();
    api.fetchCachedPluginUpdates.mockReturnValue(pending.promise);
    rerender(<PluginsSettings {...props} list={{ ...pluginList, data: list([other]) }} />);
    expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId(`plugin-${EXAMPLE.id}`)).toBeNull();
    expect(screen.getByText("Checked 30 min ago")).toBeTruthy();
    expect(screen.queryByText("Checked 2h ago")).toBeNull();

    rerender(<PluginsSettings {...props} list={{ ...pluginList, data: list([STATUS]) }} />);
    expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(3);
    expect(screen.queryByTestId(`plugin-${other.id}`)).toBeNull();
    expect(screen.queryByText(/^Checked /)).toBeNull();
    await act(async () => pending.resolve(cache([], older.checked_at)));
    expect(screen.queryByText(/^Checked /)).toBeNull();
  });

  it.each([
    ["a bare failure", { error: "offline", checked_at: "2026-12-01T01:00:00Z" }],
    ["an invalid timestamp", { error: null, checked_at: "not a timestamp" }],
    ["a missing timestamp", { error: null, checked_at: null }],
  ] as const)("does not show a check time from %s or the cache aggregate", async (_, status) => {
    const update = verdict(EXAMPLE, { needs_update: false, available: null, ...status });
    api.fetchCachedPluginUpdates.mockResolvedValue(cache([update], "2026-12-01T01:00:00Z"));
    const { result } = renderHook(() => usePluginUpdates([EXAMPLE], vi.fn(), vi.fn(), api.fetchPlugins));
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]).toEqual(update));
    expect(result.current.checkedAt).toBeNull();
  });

  it("drops cached badges after a refusal even when revisiting a manually checked list", async () => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      needs_update: true,
      available: "2",
    };
    const original = [EXAMPLE];
    const { result, rerender } = renderHook(
      ({ plugins }) => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins),
      {
        initialProps: { plugins: original },
      },
    );
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [update] });
    await act(async () => result.current.check(original));
    expect(result.current.updates[EXAMPLE.id]?.available).toBe("2");

    api.fetchCachedPluginUpdates.mockResolvedValue({
      updates: [{ ...update, available: "3" }],
      pending: [],
      checked_at: new Date().toISOString(),
    });
    rerender({ plugins: [EXAMPLE, STATUS] });
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.available).toBe("3"));

    api.fetchCachedPluginUpdates.mockResolvedValue(null);
    rerender({ plugins: original });
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]).toBeUndefined());
  });

  it("drops the old badge immediately on a same-revision reinstall, then shows a fresh manual verdict", async () => {
    const update: PluginUpdateStatus = {
      id: EXAMPLE.id,
      source: "gh:example/plugin",
      installation_id: EXAMPLE.installation_id,
      current: "abc1234",
      available: "2",
      needs_update: true,
      error: null,
      checked_at: new Date().toISOString(),
    };
    api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [update], pending: [], checked_at: null });
    const pluginList = {
      data: list([EXAMPLE]),
      setData: vi.fn(),
      error: null,
      setError: vi.fn(),
      reload: vi.fn(),
    };
    const props = {
      list: pluginList,
      pluginId: null,
      onOpenPlugin: vi.fn(),
      onClosePlugin: vi.fn(),
      onPluginsChanged: vi.fn(),
    };
    const { rerender } = render(<PluginsSettings {...props} />);
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 2");
    expect(screen.getByText("Checked just now")).toBeTruthy();

    const cached = Promise.withResolvers<null>();
    api.fetchCachedPluginUpdates.mockReturnValue(cached.promise);
    const reinstalled = { ...EXAMPLE, installation_id: "example-install-2" };
    rerender(<PluginsSettings {...props} list={{ ...pluginList, data: list([reinstalled]) }} />);
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
    expect(screen.getByTestId("plugins-yours").textContent).not.toContain("1 update available");
    expect(screen.queryByText(/^Checked /)).toBeNull();
    await act(async () => cached.resolve(null));

    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved: false,
      updates: [{ ...update, installation_id: reinstalled.installation_id, available: "3" }],
    });
    await click("plugins-check-updates");
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 3");
  });

  it.each([true, false])("rejects another installation's cached and manual results (saved: %s)", async (saved) => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: "another-installation",
      current: EXAMPLE.revision,
      available: "2",
      needs_update: true,
      error: null,
    };
    const cached = Promise.withResolvers<{ updates: (typeof update)[]; pending: []; checked_at: null }>();
    api.fetchCachedPluginUpdates.mockReturnValue(cached.promise);
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved, updates: [update] });
    const plugins = [EXAMPLE];
    const { result } = renderHook(() => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins));
    await act(async () => cached.resolve({ updates: [update], pending: [], checked_at: null }));
    expect(result.current.updates[EXAMPLE.id]).toBeUndefined();

    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toBeUndefined();
  });

  it.each([true, false])("a failed check cannot borrow another install's badge (saved: %s)", async (saved) => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      current: EXAMPLE.revision,
      available: "2",
      needs_update: true,
      error: null,
    };
    api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [update], pending: [], checked_at: null });
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved,
      updates: [
        {
          ...update,
          installation_id: "another-installation",
          available: null,
          needs_update: false,
          error: "offline",
        },
      ],
    });
    const plugins = [EXAMPLE];
    const { result } = renderHook(() => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins));
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.needs_update).toBe(true));
    api.fetchPlugins.mockResolvedValue(list([{ ...EXAMPLE, installation_id: "another-installation" }]));
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]?.needs_update).not.toBe(true);
    expect(result.current.updates[EXAMPLE.id]?.available).not.toBe("2");
  });

  it.each([true, false])("a retained failed cached verdict cannot cross a reinstall (saved: %s)", async (saved) => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      current: EXAMPLE.revision,
      available: "2",
      needs_update: true,
      error: "offline",
    };
    const cached = { updates: [update], pending: [], checked_at: null };
    const reread = Promise.withResolvers<typeof cached>();
    api.fetchCachedPluginUpdates
      .mockResolvedValueOnce(cached)
      .mockReturnValueOnce(reread.promise)
      .mockResolvedValue(cached);
    const { result, rerender } = renderHook(
      ({ plugins }) => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins),
      {
        initialProps: { plugins: [EXAMPLE] },
      },
    );
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.needs_update).toBe(true));
    const plugins = [{ ...EXAMPLE, installation_id: "example-install-2" }];
    api.fetchPlugins.mockResolvedValue(list(plugins));
    rerender({ plugins });
    const failed = { ...update, installation_id: plugins[0].installation_id, available: null, needs_update: false };
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved, updates: [failed] });
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toEqual(saved ? undefined : failed);
    await act(async () => reread.resolve(cached));
    expect(result.current.updates[EXAMPLE.id]).toEqual(saved ? undefined : failed);
  });

  it("keeps the new installation's cached result when an older manual check finishes", async () => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      needs_update: true,
      available: "2",
    };
    const original = [EXAMPLE];
    const manual = Promise.withResolvers<{ kind: "ok"; saved: false; updates: (typeof update)[] }>();
    api.fetchPluginUpdates.mockReturnValue(manual.promise);
    const { result, rerender } = renderHook(
      ({ plugins }) => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins),
      {
        initialProps: { plugins: original },
      },
    );
    act(() => void result.current.check(original));
    api.fetchCachedPluginUpdates.mockResolvedValue({
      updates: [{ ...update, installation_id: "example-install-2", available: "3" }],
      pending: [],
      checked_at: null,
    });
    rerender({ plugins: [{ ...EXAMPLE, installation_id: "example-install-2" }] });
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.available).toBe("3"));
    await act(async () => manual.resolve({ kind: "ok", saved: false, updates: [update] }));
    expect(result.current.updates[EXAMPLE.id]?.available).toBe("3");
  });

  it("drops a lost Daemon's badges and late check, then reads the current one", async () => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      needs_update: true,
      available: "2",
    };
    const cached = { updates: [update], pending: [], checked_at: null };
    api.fetchCachedPluginUpdates.mockResolvedValue(cached);
    const manual = Promise.withResolvers<{ kind: "ok"; saved: false; updates: (typeof update)[] }>();
    api.fetchPluginUpdates.mockReturnValue(manual.promise);
    const plugins = [EXAMPLE];
    const setError = vi.fn();
    const { result } = renderHook(() => usePluginUpdates(plugins, setError, vi.fn(), api.fetchPlugins));
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.available).toBe("2"));

    act(() => void result.current.check(plugins));
    act(() => setServerDown(true));
    expect(result.current.updates).toEqual({});

    api.fetchCachedPluginUpdates.mockResolvedValue({ ...cached, updates: [{ ...update, available: "3" }] });
    await act(async () => {
      setServerDown(false);
      noteDaemonChanged();
    });
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.available).toBe("3"));

    // The late answer is not shown, but what the check saved is read.
    api.fetchCachedPluginUpdates.mockResolvedValue({ ...cached, updates: [{ ...update, available: "4" }] });
    const failed = { ...update, error: "offline" };
    await act(async () => manual.resolve({ kind: "ok", saved: true, updates: [failed] }));
    await waitFor(() => expect(result.current.updates[EXAMPLE.id]?.available).toBe("4"));
    expect(setError).toHaveBeenLastCalledWith(expect.stringContaining("Check again"));
  });

  const failedStatus: PluginUpdateStatus = {
    id: "example.plugin",
    source: "gh:example/plugin",
    installation_id: "example-install",
    current: "abc1234",
    available: null,
    needs_update: false,
    error: "offline",
  };

  it("a failed first check reports its cause, not a plugin change", async () => {
    api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [], pending: [], checked_at: null });
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: true, updates: [failedStatus] });
    const setError = vi.fn();
    const plugins = [{ ...EXAMPLE, installation_id: failedStatus.installation_id }];
    const reload = vi.fn();
    const { result } = renderHook(() => usePluginUpdates(plugins, setError, vi.fn(), reload));
    await act(async () => result.current.check(plugins));
    expect(setError).toHaveBeenLastCalledWith("example.plugin: offline");
    expect(reload).not.toHaveBeenCalled();
  });

  it("a check that outlives its page raises no error", async () => {
    const answer = Promise.withResolvers<{ kind: "ok"; saved: true; updates: PluginUpdateStatus[] }>();
    api.fetchPluginUpdates.mockReturnValue(answer.promise);
    const setError = vi.fn();
    const changed = vi.fn();
    window.addEventListener(PLUGIN_UPDATES_CHANGED, changed);
    const plugins = [EXAMPLE];
    const { result, unmount } = renderHook(() => usePluginUpdates(plugins, setError, vi.fn(), api.fetchPlugins));
    let check: Promise<unknown> = Promise.resolve();
    act(() => void (check = result.current.check(plugins)));
    unmount();
    changed.mockClear();
    await act(async () => {
      answer.resolve({ kind: "ok", saved: true, updates: [] });
      await check;
    });
    window.removeEventListener(PLUGIN_UPDATES_CHANGED, changed);
    expect(setError.mock.calls).toEqual([[null]]);
    expect(changed).toHaveBeenCalledTimes(1);
  });

  it.each([true, false])("a failed check keeps the known badge and its old check time (saved: %s)", async (saved) => {
    const checked_at = "2026-12-01T09:30:00Z";
    const attempt = "2026-12-01T12:00:00Z";
    const clock = vi.spyOn(Date, "now").mockReturnValue(Date.parse(attempt));
    onTestFinished(() => void clock.mockRestore());
    const known = verdict(EXAMPLE, { available: "def5678", checked_at });
    api.fetchCachedPluginUpdates.mockResolvedValue(cache([known], checked_at));
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved,
      updates: [verdict(EXAMPLE, { available: null, needs_update: false, error: "offline", checked_at: attempt })],
    });
    renderWith();
    await screen.findByText("Checked 2h ago");
    await click("plugins-check-updates");
    const row = within(await screen.findByTestId("plugin-example.plugin"));
    expect(await row.findByText("Update check failed: offline")).toBeTruthy();
    expect(row.getByTestId("plugin-update-example.plugin").textContent).toBe("Update to def5678");
    expect(screen.getByText("Checked 2h ago")).toBeTruthy();
    expect(screen.queryByText("Checked just now")).toBeNull();
  });

  it.each(["cached", "manual"])("surfaces an unbound %s error without attaching it to a known badge", async (kind) => {
    const update: PluginUpdateStatus = {
      id: EXAMPLE.id,
      source: EXAMPLE.source!,
      installation_id: EXAMPLE.installation_id,
      current: EXAMPLE.revision!,
      available: "2",
      needs_update: true,
      error: null,
    };
    const unbound = {
      ...update,
      installation_id: null,
      available: null,
      needs_update: false,
      error: "installed lock is missing",
    };
    api.fetchCachedPluginUpdates.mockResolvedValue({
      updates: kind === "cached" ? [unbound] : [update],
      pending: [],
      checked_at: null,
    });
    renderWith();
    if (kind === "manual") {
      await screen.findByTestId("plugin-update-example.plugin");
      api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [unbound] });
      await click("plugins-check-updates");
    }
    expect(await screen.findByText(/example.plugin: installed lock is missing/)).toBeTruthy();
    expect(screen.queryByText("Update check failed: installed lock is missing")).toBeNull();
    if (kind === "cached") expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
  });

  it("refreshes the installed list before accepting a newer installation's cached verdict", async () => {
    const reinstalled = { ...EXAMPLE, installation_id: "example-install-2" };
    api.fetchPlugins.mockResolvedValueOnce(list([EXAMPLE])).mockResolvedValue(list([reinstalled]));
    api.fetchCachedPluginUpdates.mockResolvedValue({
      updates: [
        {
          id: EXAMPLE.id,
          source: EXAMPLE.source,
          installation_id: reinstalled.installation_id,
          needs_update: true,
          available: "3",
        },
      ],
      pending: [],
      checked_at: null,
    });
    renderWith();
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 3");
    expect(api.fetchPlugins).toHaveBeenCalledTimes(2);
    expect(api.fetchPluginUpdates).not.toHaveBeenCalled();
  });

  it.each(["cached", "manual"])("ignores %s verdicts the installed list cannot show", async (kind) => {
    const unapproved = { ...EXAMPLE, id: "example.edit", installation_id: null, needs_reapproval: true };
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      needs_update: true,
      available: "3",
      checked_at: new Date().toISOString(),
    };
    const verdicts = [
      { ...update, id: unapproved.id },
      { ...update, id: "example.unloadable" },
      { ...update, id: "example.broken", installation_id: null, error: "missing lock" },
      update,
    ];
    api.fetchCachedPluginUpdates.mockResolvedValue({
      updates: kind === "cached" ? verdicts : [update],
      pending: [],
      checked_at: null,
    });
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: true, updates: verdicts });
    renderWith([EXAMPLE, unapproved]);
    if (kind === "manual") {
      await click("plugins-check-updates");
      await screen.findByText("Checked just now");
    }
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 3");
    expect(screen.queryByTestId("plugin-update-example.edit")).toBeNull();
    expect(screen.queryByText(/Refresh plugins|missing lock/)).toBeNull();
    expect(api.fetchPlugins).toHaveBeenCalledTimes(1);
  });

  it.each([true, false])(
    "reconciles a fresh manual verdict after refreshing a stale list (saved: %s)",
    async (saved) => {
      const reinstalled = { ...EXAMPLE, installation_id: "example-install-2" };
      const update = {
        id: EXAMPLE.id,
        source: EXAMPLE.source,
        installation_id: EXAMPLE.installation_id,
        needs_update: true,
        available: "2",
        error: null,
      };
      api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [update], pending: [], checked_at: null });
      api.fetchPlugins.mockResolvedValueOnce(list([EXAMPLE])).mockResolvedValue(list([reinstalled]));
      renderWith();
      await screen.findByTestId("plugin-update-example.plugin");
      const fresh = { ...update, installation_id: reinstalled.installation_id, available: "3" };
      api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved, updates: [fresh] });
      if (saved) api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [fresh], pending: [], checked_at: null });
      await click("plugins-check-updates");
      expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 3");
      await waitFor(() =>
        expect((screen.getByTestId("plugins-check-updates") as HTMLButtonElement).disabled).toBe(false),
      );
      expect(screen.getByTestId("plugin-update-example.plugin").textContent).toBe("Update to 3");
      expect(api.fetchPlugins).toHaveBeenCalledTimes(2);
    },
  );

  it.each([true, false])(
    "distinguishes authoritative empty shared results from unavailable cache (available: %s)",
    async (available) => {
      const update = {
        id: EXAMPLE.id,
        source: EXAMPLE.source,
        installation_id: EXAMPLE.installation_id,
        needs_update: true,
        available: "2",
        error: null,
      };
      api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: true, updates: [update] });
      const plugins = [EXAMPLE];
      const setError = vi.fn();
      const { result } = renderHook(() => usePluginUpdates(plugins, setError, vi.fn(), api.fetchPlugins));
      await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(1));
      api.fetchCachedPluginUpdates.mockResolvedValue(null);
      if (available) api.fetchCachedPluginUpdates.mockResolvedValueOnce({ updates: [], pending: [], checked_at: null });
      await act(async () => result.current.check(plugins));
      expect(result.current.updates[EXAMPLE.id]?.available).toBe(available ? undefined : "2");
      if (available) {
        expect(api.fetchPlugins).toHaveBeenCalledTimes(1);
        expect(setError).toHaveBeenLastCalledWith(expect.stringContaining("check again"));
      }
    },
  );

  it.each([true, false])(
    "revalidates an unsaved badge when an empty cache is reread (reinstalled: %s)",
    async (reinstall) => {
      const empty = cache();
      api.fetchCachedPluginUpdates.mockResolvedValue(empty);
      api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [verdict(EXAMPLE)] });
      renderWith([EXAMPLE]);
      await screen.findByTestId("plugin-example.plugin");
      await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(1));
      await click("plugins-check-updates");
      await screen.findByTestId("plugin-update-example.plugin");
      expect(api.fetchPlugins).toHaveBeenCalledTimes(2);

      const reload = Promise.withResolvers<PluginListResponse>();
      const example = reinstall ? { ...EXAMPLE, installation_id: "example-install-2" } : EXAMPLE;
      api.fetchPlugins.mockReturnValueOnce(reload.promise).mockResolvedValue(list([example, STATUS]));
      await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
      expect(api.fetchPlugins).toHaveBeenCalledTimes(3);
      expect(screen.getByTestId("plugin-update-example.plugin")).toBeTruthy();

      // In both cases the reload changes the mounted list and can restart its cache reader.
      await act(async () => reload.resolve(list([example, STATUS])));
      expect(screen.getByTestId("plugin-example.plugin")).toBeTruthy();
      expect(screen.queryByTestId("plugin-update-example.plugin") !== null).toBe(!reinstall);
      expect(api.fetchPlugins).toHaveBeenCalledTimes(3);
    },
  );

  it.each([true, false])(
    "revalidates an incoming unsaved verdict omitted by its baseline (reinstalled: %s)",
    async (reinstall) => {
      renderWith([EXAMPLE]);
      await screen.findByTestId("plugin-example.plugin");
      await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(1));
      const baseline = Promise.withResolvers<CachedPluginUpdates>();
      api.fetchCachedPluginUpdates.mockReturnValueOnce(baseline.promise).mockResolvedValue(cache());
      api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [verdict(EXAMPLE)] });
      await click("plugins-check-updates");
      await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(2));

      const example = reinstall ? { ...EXAMPLE, installation_id: "example-install-2" } : EXAMPLE;
      api.fetchPlugins.mockResolvedValue(list([example]));
      await act(async () => baseline.resolve(cache()));
      await waitFor(() =>
        expect((screen.getByTestId("plugins-check-updates") as HTMLButtonElement).disabled).toBe(false),
      );
      expect(screen.queryByTestId("plugin-update-example.plugin") !== null).toBe(!reinstall);
      expect(api.fetchPlugins).toHaveBeenCalledTimes(2);
    },
  );

  it("reports explicit errors without unverified badges when a mixed check cannot revalidate", async () => {
    const other = { ...EXAMPLE, id: "other.plugin", source: "gh:example/other", installation_id: "other-install-1" };
    api.fetchCachedPluginUpdates.mockResolvedValue(cache());
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved: false,
      updates: [verdict(EXAMPLE), verdict(other, { available: null, needs_update: false, error: "offline" })],
    });
    renderWith([EXAMPLE, other]);
    await screen.findByTestId("plugin-other.plugin");
    await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(1));

    const reload = Promise.withResolvers<null>();
    api.fetchPlugins.mockReturnValueOnce(reload.promise);
    await click("plugins-check-updates");
    await waitFor(() => expect(api.fetchPlugins).toHaveBeenCalledTimes(2));
    await act(async () => reload.resolve(null));

    expect(screen.getByText(/Refresh plugins and check again/).textContent).toContain("other.plugin: offline");
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
  });

  it("does not mistake the oldest plugin dropping out for new shared evidence about another plugin", async () => {
    const other = { ...EXAMPLE, id: "other.plugin", source: "gh:example/other", installation_id: "other-install-1" };
    const older = verdict(EXAMPLE, { checked_at: "2026-12-01T01:00:00Z" });
    const oldest = verdict(other, { checked_at: "2026-12-01T00:00:00Z" });
    const manual = verdict(EXAMPLE, { available: "3", checked_at: "2026-12-01T01:00:00.000000001Z" });
    const both = cache([older, oldest], oldest.checked_at);
    api.fetchCachedPluginUpdates.mockResolvedValue(both);
    const plugins = [EXAMPLE, other];
    const { result } = renderHook(() => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins));
    await waitFor(() => expect(result.current.updates[other.id]).toEqual(oldest));
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [manual] });
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toEqual(manual);

    const otherUpdate = { ...oldest, checked_at: "2026-12-01T00:01:00Z" };
    api.fetchCachedPluginUpdates.mockResolvedValue(cache([older, otherUpdate], otherUpdate.checked_at));
    await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
    expect(result.current.updates[other.id]).toEqual(otherUpdate);
    expect(result.current.updates[EXAMPLE.id]).toEqual(manual);

    api.fetchCachedPluginUpdates.mockResolvedValue(cache([older], older.checked_at));
    await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
    expect(result.current.updates[EXAMPLE.id]).toEqual(manual);
    expect(result.current.updates[other.id]).toBeUndefined();

    const newer = { ...older, checked_at: "2026-12-01T01:00:00.000000002Z" };
    api.fetchCachedPluginUpdates.mockResolvedValue(cache([newer], newer.checked_at));
    await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
    expect(result.current.updates[EXAMPLE.id]).toEqual(newer);
  });

  it("keeps a newer unsaved verdict through an unreadable baseline and a later failed check", async () => {
    const older = verdict(EXAMPLE, { checked_at: "2026-12-01T01:00:00Z" });
    const manual = verdict(EXAMPLE, { available: "3", checked_at: "2026-12-01T02:00:00Z" });
    const stale = cache([older], older.checked_at);
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [manual] });
    const plugins = [EXAMPLE];
    const { result } = renderHook(() => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins));
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toEqual(manual);

    api.fetchCachedPluginUpdates.mockResolvedValue(stale);
    await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
    expect(result.current.updates[EXAMPLE.id]).toEqual(manual);

    const failed = { ...manual, needs_update: false, available: null, error: "offline", checked_at: null };
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [failed] });
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toEqual({ ...manual, error: "offline" });

    api.fetchCachedPluginUpdates.mockResolvedValue(cache([{ ...older, checked_at: "2026-12-01T01:30:00Z" }]));
    await act(async () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED)));
    expect(result.current.updates[EXAMPLE.id]).toEqual({ ...manual, error: "offline" });
  });

  it("a failed unsaved manual check rereads known verdicts before the initial cache arrives", async () => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      needs_update: true,
      available: "2",
      error: null,
    };
    const cached = { updates: [update], pending: [], checked_at: null };
    const initial = Promise.withResolvers<typeof cached>();
    api.fetchCachedPluginUpdates.mockReturnValueOnce(initial.promise).mockResolvedValue(cached);
    const plugins = [EXAMPLE];
    const { result } = renderHook(() => usePluginUpdates(plugins, vi.fn(), vi.fn(), api.fetchPlugins));
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved: false,
      updates: [{ ...update, needs_update: false, available: null, error: "offline" }],
    });
    await act(async () => result.current.check(plugins));
    expect(result.current.updates[EXAMPLE.id]).toEqual({ ...update, error: "offline" });
    await act(async () => initial.resolve({ ...cached, updates: [{ ...update, available: "obsolete" }] }));
    expect(result.current.updates[EXAMPLE.id]).toEqual({ ...update, error: "offline" });
  });

  it("keeps an unsaved no-update verdict when a later offline check reads old cache before the initial read arrives", async () => {
    const update = {
      id: EXAMPLE.id,
      source: EXAMPLE.source,
      installation_id: EXAMPLE.installation_id,
      current: EXAMPLE.revision,
      needs_update: true,
      available: "2",
      error: null,
    };
    const cached = { updates: [update], pending: [], checked_at: null };
    const initial = Promise.withResolvers<typeof cached>();
    api.fetchCachedPluginUpdates.mockReturnValueOnce(initial.promise).mockResolvedValue(cached);
    renderWith();
    await screen.findByTestId("plugin-example.plugin");
    await waitFor(() => expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(1));
    const current = { ...update, needs_update: false, available: null, checked_at: new Date().toISOString() };
    api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", saved: false, updates: [current] });
    await click("plugins-check-updates");
    await screen.findByText("Checked just now");
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
    // The initial read and the check's baseline; its own announcement triggers no third read.
    expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(2);

    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      saved: false,
      updates: [{ ...current, error: "offline" }],
    });
    await click("plugins-check-updates");
    await screen.findByText("Update check failed: offline");
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
    expect(screen.getByTestId("plugins-yours").textContent).not.toContain("1 update available");
    await act(async () => initial.resolve(cached));
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
    expect(screen.getByText("Update check failed: offline")).toBeTruthy();
  });

  it.each(["visibility", "shared-change"])(
    "refreshes mounted badges on %s only when shared verdicts change",
    async (signal) => {
      const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
      try {
        const update = {
          id: EXAMPLE.id,
          source: EXAMPLE.source,
          installation_id: EXAMPLE.installation_id,
          current: EXAMPLE.revision,
          needs_update: true,
          available: "2",
          error: null,
        };
        const cached = { updates: [update], pending: [], checked_at: null };
        api.fetchCachedPluginUpdates.mockResolvedValue(cached);
        renderWith();
        await screen.findByTestId("plugin-update-example.plugin");
        api.fetchPluginUpdates.mockResolvedValue({
          kind: "ok",
          saved: false,
          updates: [{ ...update, needs_update: false, available: null }],
        });
        await click("plugins-check-updates");
        await waitFor(() => expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull());
        await act(async () => {
          if (signal === "visibility") document.dispatchEvent(new Event("visibilitychange"));
          else window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED));
        });
        expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(3);
        expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();

        api.fetchCachedPluginUpdates.mockResolvedValue({ ...cached, updates: [{ ...update, available: "3" }] });
        await act(async () => {
          if (signal === "visibility") document.dispatchEvent(new Event("visibilitychange"));
          else window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED));
        });
        expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 3");
        expect(screen.getByTestId("plugins-yours").textContent).toContain("1 update available");
        expect(api.fetchCachedPluginUpdates).toHaveBeenCalledTimes(4);
        expect(api.fetchPluginUpdates).toHaveBeenCalledTimes(1);
      } finally {
        visibility.mockRestore();
      }
    },
  );

  it("a safe update reviews a truncated changelog before applying", async () => {
    await openReview(
      safePreview(
        changelog({
          entries: [{ kind: "commit", sha: "abcdef1234", subject: "fix: a bug", url: null }],
          truncated: true,
          more_url: "https://github.com/example/plugin/compare/aaa...bbb",
        }),
      ),
    );
    expect((await screen.findByTestId("plugin-update-changelog")).textContent).toContain("fix: a bug");
    expect(screen.getByTestId("plugin-update-changelog-more").getAttribute("href")).toBe(
      "https://github.com/example/plugin/compare/aaa...bbb",
    );
    expect(screen.queryByTestId("plugin-update-added-caps")).toBeNull();
    expect(api.applyPluginUpdate).not.toHaveBeenCalled();
    await click("plugin-update-approve");
    await waitFor(() => expect(api.applyPluginUpdate).toHaveBeenCalledWith("example.plugin", "treeC||community"));
    await screen.findByTestId("plugin-job-modal");
  });

  it("surfaces a preview error inline", async () => {
    await openReview({ kind: "error", message: "no published release" });
    expect(await screen.findByText("no published release")).toBeTruthy();
  });
});

describe("marketplace", () => {
  const installConsent: PluginInstallPreviewResult = {
    kind: "ok",
    consent: {
      id: "acme.widget",
      version: "1.0.0",
      source: "gh:acme/widget",
      notice: "installing the latest release v1.0.0",
      unverified: false,
      validation: "community",
      capabilities: ["net"],
      ui: [],
      build_steps: ["sh build.sh"],
      agent_integrations: [{ tool: "session-agent", command: "agent --flag" }],
      fingerprint: "treeA||community",
    },
  };

  async function search() {
    renderWith();
    await click("plugins-tab-marketplace");
    await click("plugins-discover");
  }

  it("Install previews the gh: source, discloses access, and starts the pinned job", async () => {
    api.previewPluginInstall.mockResolvedValue(installConsent);
    await search();
    await click("plugins-install-gh:acme/widget");
    await waitFor(() => expect(api.previewPluginInstall).toHaveBeenCalledWith("gh:acme/widget"));
    expect((await screen.findByTestId("plugin-install-caps")).textContent).toContain("net");
    expect(screen.getByTestId("plugin-install-agent-integrations").textContent).toContain(
      "session-agent: agent --flag",
    );
    expect(screen.getByTestId("plugin-install-build-steps").textContent).toContain("sh build.sh");
    await click("plugin-install-approve");
    await waitFor(() => expect(api.startPluginInstall).toHaveBeenCalledWith("gh:acme/widget", "treeA||community"));
    await waitFor(() => expect(screen.queryByTestId("plugin-install-consent-modal")).toBeNull());
    await screen.findByTestId("plugin-job-modal");
  });
  it("discloses plugin agent commands when they are the only install access", async () => {
    if (installConsent.kind !== "ok") throw new Error("expected an install consent fixture");
    api.previewPluginInstall.mockResolvedValue({
      kind: "ok",
      consent: {
        ...installConsent.consent,
        capabilities: [],
        ui: [],
        build_steps: [],
        agent_integrations: [{ tool: "session-agent", command: "TOKEN=local agent --flag" }],
      },
    });
    await search();
    await click("plugins-install-gh:acme/widget");
    expect((await screen.findByTestId("plugin-install-agent-integrations")).textContent).toContain(
      "session-agent: TOKEN=local agent --flag",
    );
  });

  it("surfaces a preview error without opening the consent modal", async () => {
    api.previewPluginInstall.mockResolvedValue({ kind: "error", message: "no published release" });
    await search();
    await click("plugins-install-gh:acme/widget");
    expect((await screen.findByTestId("plugins-discover-error")).textContent).toContain("no published release");
    expect(screen.queryByTestId("plugin-install-consent-modal")).toBeNull();
  });
});

describe("uninstall and job progress", () => {
  async function uninstall() {
    renderWith(undefined, EXAMPLE.id);
    await click("plugin-uninstall-example.plugin");
    await screen.findByTestId("plugin-uninstall-confirm");
  }

  it("cancelling starts no job; confirming follows the job log and closes to a refreshed list", async () => {
    api.fetchPluginJob.mockResolvedValue(jobResult("succeeded", "uninstalled example.plugin"));
    await uninstall();
    await click("plugin-uninstall-cancel");
    await waitFor(() => expect(screen.queryByTestId("plugin-uninstall-confirm")).toBeNull());
    expect(api.startPluginUninstall).not.toHaveBeenCalled();
    await click("plugin-uninstall-example.plugin");
    await click("plugin-uninstall-confirm-button");
    await waitFor(() => expect(api.startPluginUninstall).toHaveBeenCalledWith("example.plugin"));
    const log = await screen.findByTestId("plugin-job-log");
    await waitFor(() => expect(log.textContent).toContain("uninstalled example.plugin"));
    api.fetchPlugins.mockResolvedValue(list([STATUS]));
    await click("plugin-job-close");
    await waitFor(() => expect(screen.queryByTestId("plugin-job-modal")).toBeNull());
    // The page of a plugin that is gone gives way to the list.
    await screen.findByTestId("plugin-aoe.status");
  });

  it("a row's ⋯ offers Uninstall, with the same confirm, and the plugin's GitHub page", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    // Without a recorded source the Daemon can't uninstall it and there is no page to open, so it has no ⋯.
    renderWith([STATUS, EXAMPLE, { ...EXAMPLE, id: "local.plugin", name: "Local", source: null }]);
    fireEvent.click(await screen.findByRole("button", { name: "More for Example" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "View on GitHub" }));
    expect(open).toHaveBeenCalledWith("https://github.com/example/plugin", "_blank", "noopener");
    fireEvent.click(screen.getByRole("button", { name: "More for Example" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Uninstall" }));
    expect(document.activeElement).toBe(screen.getByTestId("plugin-uninstall-cancel"));
    await click("plugin-uninstall-confirm-button");
    await waitFor(() => expect(api.startPluginUninstall).toHaveBeenCalledWith("example.plugin"));
    expect(screen.queryByRole("button", { name: "More for Agent Status Detection" })).toBeNull();
    expect(screen.queryByRole("button", { name: "More for Local" })).toBeNull();
    open.mockRestore();
  });

  it("leaves the user where they went while the list was still refreshing", async () => {
    onClosePlugin.mockReset();
    const { unmount } = renderWith([EXAMPLE], EXAMPLE.id);
    await click("plugin-uninstall-example.plugin");
    await click("plugin-uninstall-confirm-button");
    let refreshed!: (value: PluginListResponse) => void;
    api.fetchPlugins.mockReturnValue(new Promise((resolve) => (refreshed = resolve)));
    await click("plugin-job-close");
    unmount();
    await act(async () => refreshed(list([STATUS])));
    expect(onClosePlugin).not.toHaveBeenCalled();
  });
});
