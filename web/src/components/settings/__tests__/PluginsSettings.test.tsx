// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { useState } from "react";
import { act, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";

import type {
  PluginInstallPreviewResult,
  PluginJobResult,
  PluginListResponse,
  PluginToggleResult,
  PluginUpdateChangelog,
  PluginUpdatePreviewResult,
  PluginUpdateStatus,
  PluginView,
} from "../../../lib/api";

const api = vi.hoisted(() => ({
  fetchPlugins: vi.fn(),
  setPluginEnabled: vi.fn(),
  fetchPluginUpdates: vi.fn(),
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
const registryRevision = vi.hoisted(() => ({ current: 0 }));
const daemonGeneration = vi.hoisted(() => ({ current: 0 }));
vi.mock("../../../lib/pluginUiContext", () => ({
  usePluginUiGeneration: () => daemonGeneration.current,
  usePluginUiRegistryRevision: () => registryRevision.current,
}));

import { PluginsSettings } from "../PluginsSettings";
import { usePluginList } from "../pluginFlows";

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
  daemonGeneration.current = 0;
  Object.values(api).forEach((fn) => fn.mockReset());
  reportInfo.mockReset();
  api.fetchPlugins.mockResolvedValue(list());
  api.fetchPluginUpdates.mockResolvedValue({ kind: "ok", updates: [] });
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
    // A check needs the list to know which version each result is for.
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

  it("a late toggle response cannot replace a newer snapshot that withdrew the plugin", async () => {
    const active = { ...EXAMPLE, enabled: true };
    const withdrawn = list([{ ...active, withdrawn: true }]);
    const toggle = Promise.withResolvers<PluginToggleResult>();
    api.setPluginEnabled.mockReturnValueOnce(toggle.promise);
    const view = renderWith([active], EXAMPLE.id);
    fireEvent.click(await screen.findByLabelText("Enable Example"));
    await waitFor(() => expect(api.setPluginEnabled).toHaveBeenCalledWith(EXAMPLE.id, false));

    api.fetchPlugins.mockResolvedValue(withdrawn);
    registryRevision.current += 1;
    view.rerender(<Host initial={EXAMPLE.id} />);
    await screen.findByText("This version was withdrawn");
    const read = Promise.withResolvers<PluginListResponse>();
    api.fetchPlugins.mockReturnValueOnce(read.promise);
    await act(async () => toggle.resolve({ kind: "ok", data: list([{ ...active, enabled: false }]) }));
    expect(screen.getByText("This version was withdrawn")).toBeTruthy();
    await act(async () => read.resolve(withdrawn));
    expect(screen.queryByRole("switch")).toBeNull();
  });

  it("a row opens the plugin's own page with only its settings", async () => {
    renderWith([STATUS, { ...EXAMPLE, enabled: true }], null, "Settings");
    await click("plugin-open-example.plugin");
    expect(screen.getByText("Settings of example.plugin")).toBeTruthy();
    expect(screen.queryByTestId("plugin-aoe.status")).toBeNull();
  });

  it("turning a plugin on from its page removes the disabled settings notice", async () => {
    renderWith([EXAMPLE], EXAMPLE.id);
    await screen.findByText("Turn Example on to see its settings.");
    api.setPluginEnabled.mockResolvedValue({ kind: "ok", data: list([{ ...EXAMPLE, enabled: true }]) });
    fireEvent.click(screen.getByLabelText("Enable Example"));
    await screen.findByText("Example has no settings.");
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
  const outdated = (status: Partial<PluginUpdateStatus>) =>
    api.fetchPluginUpdates.mockResolvedValue({
      kind: "ok",
      updates: [
        {
          id: "example.plugin",
          source: "gh:example/plugin",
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
    await waitFor(() => expect(api.dismissPluginUpdate).toHaveBeenCalledWith("example.plugin", "treeB||community"));
    expect(api.applyPluginUpdate).not.toHaveBeenCalled();
    if (failed) {
      expect((await screen.findByTestId("plugin-update-consent-error")).textContent).toContain("read-only");
      expect(screen.getByTestId("plugin-update-consent-modal")).toBeTruthy();
      await screen.findByTestId("plugin-update-example.plugin");
    } else {
      await waitFor(() => expect(screen.queryByTestId("plugin-update-consent-modal")).toBeNull());
    }
  });

  it("lists your plugins apart from built-in ones, and keeps the last check for the next visit", async () => {
    outdated({});
    const first = renderWith();
    await click("plugins-check-updates");
    const yours = await screen.findByTestId("plugins-yours");
    await waitFor(() => expect(yours.textContent).toContain("1 update available"));
    expect(within(yours).getByTestId("plugin-update-example.plugin").textContent).toBe("Update to def5678");
    const builtIn = screen.getByTestId("plugins-built-in");
    expect(within(builtIn).getByTestId("plugin-aoe.status").textContent).not.toContain(STATUS.version);
    first.unmount();

    // A later visit shows the stored result without checking again, until the plugin is reinstalled, even at the same version.
    api.fetchPluginUpdates.mockClear();
    const second = renderWith();
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to def5678");
    expect(screen.getByText("Checked just now")).toBeTruthy();
    expect(api.fetchPluginUpdates).not.toHaveBeenCalled();
    second.unmount();
    renderWith([STATUS, { ...EXAMPLE, revision: "def5678" }]);
    await screen.findByTestId("plugin-example.plugin");
    expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull();
    expect(screen.getByTestId("plugins-yours").textContent).not.toContain("update available");
  });

  it("an offered release that is withdrawn later goes away, though the installed revision stays", async () => {
    outdated({ featured_revision: "pins1" });
    const view = renderWith([{ ...EXAMPLE, featured_revision: "pins1" }]);
    await click("plugins-check-updates");
    await screen.findByTestId("plugin-update-example.plugin");
    api.fetchPlugins.mockResolvedValue(list([{ ...EXAMPLE, featured_revision: "pins2" }]));
    registryRevision.current += 1;
    view.rerender(<Host initial={null} />);
    await waitFor(() => expect(screen.queryByTestId("plugin-update-example.plugin")).toBeNull());
  });

  it("a withdrawn plugin without a replacement says so, not that the check failed", async () => {
    outdated({ available: null, needs_update: false, withdrawn: "no_replacement" });
    renderWith([STATUS, { ...EXAMPLE, withdrawn: true }]);
    await click("plugins-check-updates");
    const row = await screen.findByTestId("plugin-example.plugin");
    await within(row).findByText(/no replacement yet\. Check again later, or uninstall it\./);
    expect(row.textContent).not.toContain("failed");
    await click("plugin-open-example.plugin");
    await screen.findByText(/no replacement yet/);
    expect(screen.getByRole("button", { name: "Check for updates" })).toBeTruthy();
  });

  it("only shows a withdrawn plugin's host upgrade guidance for the checked host", async () => {
    outdated({ available: null, needs_update: false, withdrawn: "update", reason: "requires_newer_host" });
    const plugins = [STATUS, { ...EXAMPLE, withdrawn: true }];
    const view = renderWith(plugins);
    await click("plugins-check-updates");
    const row = await screen.findByTestId("plugin-example.plugin");
    await within(row).findByText(/Upgrade AoE to install it/);
    expect(within(row).queryByTestId("plugin-update-example.plugin")).toBeNull();
    await click("plugin-open-example.plugin");
    await screen.findByText(/Upgrade AoE to install it/);
    expect(screen.getByRole("button", { name: "Check for updates" })).toBeTruthy();

    daemonGeneration.current += 1;
    view.rerender(<Host initial={null} />);
    expect(screen.queryByText(/Upgrade AoE to install it/)).toBeNull();
    view.unmount();
    renderWith(plugins, EXAMPLE.id);
    await screen.findByTestId("plugin-page-example.plugin");
    expect(screen.queryByText(/Upgrade AoE to install it/)).toBeNull();
  });

  it.each([null, EXAMPLE.id])("a check that withdraws an active plugin updates the open page (%s)", async (open) => {
    outdated({ available: null, needs_update: false, withdrawn: "no_replacement" });
    renderWith([STATUS, { ...EXAMPLE, enabled: true }], open);
    const shown = await screen.findByTestId(open ? "plugin-page-example.plugin" : "plugin-example.plugin");
    expect(within(shown).getByRole("switch")).toBeTruthy();
    api.fetchPlugins.mockResolvedValue(list([STATUS, { ...EXAMPLE, enabled: true, withdrawn: true }]));
    fireEvent.click(screen.getByRole("button", { name: "Check for updates" }));
    await within(shown).findByText(/no replacement yet/);
    expect(within(shown).queryByRole("switch")).toBeNull();
    expect(shown.textContent).not.toContain("Up to date");
  });

  it("a withdrawn plugin offers its replacement and Uninstall, and no switch", async () => {
    outdated({ available: "0.0.9" });
    renderWith([STATUS, { ...EXAMPLE, withdrawn: true }]);
    const row = await screen.findByTestId("plugin-example.plugin");
    expect(row.textContent).toContain("withdrawn");
    expect(within(row).queryByRole("switch")).toBeNull();
    expect(within(row).getByRole("button", { name: "More for Example" })).toBeTruthy();
    await click("plugins-check-updates");
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to 0.0.9");
  });

  it("a check another tab started later keeps its result, whatever its clock said", async () => {
    let finish!: (res: unknown) => void;
    api.fetchPluginUpdates.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
    renderWith();
    await click("plugins-check-updates");
    // Another tab starts a check after this one and saves an update, stamped earlier by its clock.
    const later = Number(localStorage.getItem("aoe-plugin-update-checks-started")) + 1;
    localStorage.setItem("aoe-plugin-update-checks-started", String(later));
    const update = { id: "example.plugin", source: "gh:example/plugin", current: "abc1234", available: "def5678" };
    const saved = { ...update, needs_update: true, error: null, installed: EXAMPLE.revision };
    const check = { at: 0, seq: later, updates: { [update.id]: saved } };
    localStorage.setItem("aoe-plugin-update-check", JSON.stringify(check));
    finish({ kind: "ok", updates: [] });
    expect((await screen.findByTestId("plugin-update-example.plugin")).textContent).toBe("Update to def5678");
  });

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
