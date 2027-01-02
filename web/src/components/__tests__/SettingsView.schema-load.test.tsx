// @vitest-environment jsdom
/// <reference lib="es2024.promise" />

import { useEffect, useState } from "react";
import { describe, expect, it, vi, beforeEach } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { PluginUiProvider, usePluginUiRead } from "../../lib/pluginUiContext";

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

/** What the next `ui-state` read reports. */
const daemon = vi.hoisted(() => ({ registryRevision: 0 }));

vi.mock("../../lib/api", () => ({
  fetchPluginUiState: vi.fn(() =>
    Promise.resolve({ entries: [], notifications: [], registry_revision: daemon.registryRevision }),
  ),
  refreshSettingsSchema: vi.fn(() => Promise.resolve(null)),
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ worktree: {} })),
  // First load fails (returns null), retry succeeds. Closure reads
  // WORKTREE_SCHEMA lazily (the mock factory is hoisted above the const).
  getSettingsSchema: (() => {
    let calls = 0;
    return vi.fn(() => Promise.resolve(calls++ === 0 ? null : WORKTREE_SCHEMA));
  })(),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
}));

function renderView(tab: string, field?: string) {
  return render(
    <SettingsView onClose={() => {}} tab={tab} onSelectTab={vi.fn()} onServerAboutRefresh={() => {}} field={field} />,
  );
}

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(() => {
  resetSettingsStore();
  vi.clearAllMocks();
  daemon.registryRevision = 0;
});

const plugin = (id: string, over: Partial<api.PluginView> = {}): api.PluginView => ({
  id,
  name: id,
  version: "1.0.0",
  description: "",
  icon: null,
  icon_asset_url: null,
  enabled: true,
  builtin: false,
  validation: "community",
  source: `gh:${id}`,
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
  withdrawn: false,
  revision: "aaa",
  featured_revision: null,
  ...over,
});
const list = (kit: Partial<api.PluginView> = {}): api.PluginListResponse => ({
  plugins: [plugin("acme.kit", kit), plugin("acme.other")],
  load_errors: [],
});
const REPLACED = { version: "2.0.0", revision: "bbb" };

const schemaWith = (kitField: string) => [
  ...WORKTREE_SCHEMA,
  ...[
    ["acme.kit", kitField],
    ["acme.other", "other_token"],
  ].map(([id, field]) => ({
    ...WORKTREE_SCHEMA[0]!,
    section: `plugin:${id}`,
    field: field!,
    label: field!,
    web_write: { policy: "allow" },
    profile_overridable: false,
  })),
];
const OLD_SCHEMA = schemaWith("legacy_token");
const NEW_SCHEMA = schemaWith("fresh_token");

/** Holds the next call of `mock` until `answer`; `started` settles when the view makes it. */
function holdNext<T>(mock: (...args: never[]) => Promise<T>) {
  const started = Promise.withResolvers<void>();
  const reply = Promise.withResolvers<T>();
  vi.mocked(mock).mockImplementationOnce(() => {
    started.resolve();
    return reply.promise;
  });
  return {
    started: () => act(() => started.promise),
    answer: (value: T) => act(async () => reply.resolve(value)),
  };
}

type ReadUiState = () => Promise<api.PluginUiState | null>;

function RoutedSettings(props: { tab: string; plugin: string | null; onRead: (read: ReadUiState) => void }) {
  const [route, setRoute] = useState({ tab: props.tab, plugin: props.plugin });
  const read = usePluginUiRead();
  const { onRead } = props;
  useEffect(() => onRead(read), [onRead, read]);
  return (
    <SettingsView
      onClose={() => {}}
      tab={route.tab}
      plugin={route.plugin}
      onSelectTab={(tab, plugin) => setRoute({ tab, plugin: plugin ?? null })}
      onServerAboutRefresh={() => {}}
    />
  );
}

/** Mounts Settings under the real UI-state provider with the old list and schema committed, and a search open. */
async function mountWithOldPlugin(tab: string, openPlugin: string | null = null) {
  const firstList = holdNext(api.fetchPlugins);
  const firstSchema = holdNext(api.getSettingsSchema);
  let read!: ReadUiState;
  render(
    <PluginUiProvider>
      <RoutedSettings tab={tab} plugin={openPlugin} onRead={(next) => (read = next)} />
    </PluginUiProvider>,
  );
  await firstList.started();
  await firstList.answer(list());
  await firstSchema.started();
  await firstSchema.answer(OLD_SCHEMA);
  fireEvent.change(screen.getByPlaceholderText("Search settings..."), { target: { value: "te" } });
  return async (registryRevision: number) => {
    daemon.registryRevision = registryRevision;
    await act(() => read());
  };
}

const hit = (section: string, field: string) => screen.queryByTestId(`settings-search-hit-${section}-${field}`);
const kitHit = (field: string) => hit("plugin:acme.kit", field);
const row = (key: string) => document.querySelector(`[data-settings-field="${key}"]`);

function expectUnaffectedHits() {
  expect(hit("plugin:acme.other", "other_token")).not.toBeNull();
  expect(hit("worktree", "path_template")).not.toBeNull();
}

describe("SettingsView registry revisions", () => {
  it("withdraws an open plugin's setting and search hit before the schema answers", async () => {
    const deliver = await mountWithOldPlugin("plugins", "acme.kit");
    expect(row("plugin:acme.kit.legacy_token")).not.toBeNull();
    expect(kitHit("legacy_token")).not.toBeNull();

    const nextList = holdNext(api.fetchPlugins);
    const nextSchema = holdNext(api.refreshSettingsSchema);
    await deliver(1);
    await nextList.started();
    await nextList.answer(list({ withdrawn: true }));

    expect(await screen.findByText("This version was withdrawn")).toBeTruthy();
    expect(screen.getByTestId("plugin-page-acme.kit")).toBeTruthy();
    expect(row("plugin:acme.kit.legacy_token")).toBeNull();
    expect(kitHit("legacy_token")).toBeNull();
    expectUnaffectedHits();

    // A schema that still lists the withdrawn plugin's field does not bring it back.
    await nextSchema.started();
    await nextSchema.answer(OLD_SCHEMA);
    expect(row("plugin:acme.kit.legacy_token")).toBeNull();
    expect(kitHit("legacy_token")).toBeNull();
    expectUnaffectedHits();
  });

  it("keeps unrelated fields visible and offers a retry when a revision cannot refresh the plugin list", async () => {
    const deliver = await mountWithOldPlugin("worktrees");
    const unavailable = holdNext(api.fetchPlugins);
    await deliver(1);
    await unavailable.started();
    await unavailable.answer(null);
    expect(screen.getByText("Failed to refresh plugin settings.")).toBeTruthy();
    expectUnaffectedHits();

    vi.mocked(api.fetchPlugins).mockResolvedValueOnce(list({ withdrawn: true }));
    vi.mocked(api.refreshSettingsSchema).mockResolvedValueOnce(OLD_SCHEMA);
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(kitHit("legacy_token")).toBeNull());
    expectUnaffectedHits();
  });

  it("masks a replaced plugin until its schema lands, ignores overtaken reads and jumps to the new field", async () => {
    const deliver = await mountWithOldPlugin("worktrees");
    expect(kitHit("legacy_token")).not.toBeNull();

    // Revision 1 accepts an unchanged list; its schema stays unanswered.
    const list1 = holdNext(api.fetchPlugins);
    const schema1 = holdNext(api.refreshSettingsSchema);
    await deliver(1);
    await list1.started();
    await list1.answer(list());
    await schema1.started();

    // Revision 2's list stays unanswered while revision 3 delivers the replacement.
    const list2 = holdNext(api.fetchPlugins);
    await deliver(2);
    await list2.started();
    const list3 = holdNext(api.fetchPlugins);
    const schema3 = holdNext(api.refreshSettingsSchema);
    await deliver(3);
    await list3.started();
    await list3.answer(list(REPLACED));
    await schema3.started();

    expect(kitHit("legacy_token")).toBeNull();
    expect(kitHit("fresh_token")).toBeNull();
    expectUnaffectedHits();

    await list2.answer(list());
    expect(kitHit("legacy_token")).toBeNull();
    expectUnaffectedHits();

    await schema3.answer(NEW_SCHEMA);
    expect(kitHit("fresh_token")).not.toBeNull();
    expect(kitHit("legacy_token")).toBeNull();

    await schema1.answer(OLD_SCHEMA);
    expect(kitHit("fresh_token")).not.toBeNull();
    expect(kitHit("legacy_token")).toBeNull();
    expectUnaffectedHits();

    fireEvent.click(kitHit("fresh_token")!);
    await waitFor(() =>
      expect(row("plugin:acme.kit.fresh_token")?.classList.contains("animate-settings-highlight")).toBe(true),
    );
    expect(screen.getByTestId("plugin-page-acme.kit")).toBeTruthy();
    expect(row("plugin:acme.kit.legacy_token")).toBeNull();
  });
});

describe("SettingsView schema load", () => {
  it("shows an error + retry when the schema fails, then recovers", async () => {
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
});
