// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";

vi.mock("./api", () => ({ fetchSettings: vi.fn() }));

import { fetchSettings, type SaveOutcome } from "./api";
import {
  loadSettings,
  resetSettingsStore,
  saveField,
  trackSave,
  useProfileSettings,
  type SettingsView,
} from "./settingsStore";

function deferred<T>() {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

const plugins = (list: string[]) => ({ web: { list } });
const listOf = (hook: { result: { current: SettingsView } }) =>
  (hook.result.current.settings?.web as { list: string[] } | undefined)?.list;

const pluginSettings = (list: string[]) => ({ plugins: { x: { settings: { list } } } });
const pluginList = (hook: { result: { current: SettingsView } }) =>
  (hook.result.current.settings?.plugins as { x: { settings: { list: string[] } } } | undefined)?.x.settings.list;

async function seedPluginProfile(profile: string, list: string[]) {
  vi.mocked(fetchSettings).mockResolvedValueOnce(pluginSettings(list));
  loadSettings(profile);
  const hook = renderHook(() => useProfileSettings(profile));
  await waitFor(() => expect(pluginList(hook)).toEqual(list));
  return hook;
}

beforeEach(() => {
  resetSettingsStore();
  // Unscripted fetches (a retry after the test is over) hang instead of resolving to undefined.
  vi.mocked(fetchSettings)
    .mockReset()
    .mockReturnValue(new Promise(() => {}));
});

async function seed(profile: string, list: string[]) {
  vi.mocked(fetchSettings).mockResolvedValueOnce(plugins(list));
  loadSettings(profile);
  const hook = renderHook(() => useProfileSettings(profile));
  await waitFor(() => expect(hook.result.current.settings).not.toBeNull());
  return hook;
}

describe("settings store", () => {
  it("composes two removals across a remount and sends them in order", async () => {
    const first = await seed("main", ["a", "b", "c"]);
    const a = deferred<SaveOutcome>();
    const sendA = vi.fn(() => a.promise);
    const sendB = vi.fn(async (): Promise<SaveOutcome> => "committed");

    void saveField("main", "web", "list", ["b", "c"], sendA);
    first.unmount();

    // A remounted widget reads the edit still waiting on its PATCH, so removing `b` yields `[c]`.
    const second = renderHook(() => useProfileSettings("main"));
    expect(listOf(second)).toEqual(["b", "c"]);
    const next = (listOf(second) ?? []).filter((x) => x !== "b");
    void saveField("main", "web", "list", next, sendB);
    expect(sendB).not.toHaveBeenCalled();

    await act(async () => a.resolve("committed"));
    await waitFor(() => expect(sendB).toHaveBeenCalledTimes(1));
    expect(listOf(second)).toEqual(["c"]);
  });

  it("reports a rejected save and restores the server value", async () => {
    const hook = await seed("main", ["a", "b"]);
    vi.mocked(fetchSettings).mockResolvedValueOnce(plugins(["a", "b"]));
    let ok = true;
    await act(async () => {
      ok = await saveField("main", "web", "list", ["b"], async () => "rejected");
    });
    expect(ok).toBe(false);
    expect(hook.result.current.error).toBe("Failed to save, please try again");
    await waitFor(() => expect(listOf(hook)).toEqual(["a", "b"]));
  });

  it("refetches when a GET was overtaken by a save that has since committed", async () => {
    const hook = await seed("main", ["a", "b", "c"]);
    // A mount-time GET still in flight when the user edits; the TUI changed the list meanwhile.
    const stale = deferred<Record<string, unknown>>();
    vi.mocked(fetchSettings)
      .mockReturnValueOnce(stale.promise)
      .mockResolvedValueOnce(plugins(["x", "b"]));
    loadSettings("main");
    await act(async () => {
      await saveField("main", "web", "flag", true, async () => "committed");
    });
    await act(async () => stale.resolve(plugins(["a", "b", "c"])));

    await waitFor(() => expect(listOf(hook)).toEqual(["x", "b"]));
  });

  it("resends an edit that never landed, then leaves it unresolved on screen with a persistent error", async () => {
    const hook = await seed("main", ["a", "b"]);
    vi.mocked(fetchSettings).mockResolvedValue(plugins(["a", "b"]));
    const send = vi.fn(async (): Promise<SaveOutcome> => "uncertain");

    await act(async () => {
      await saveField("main", "web", "list", ["b"], send);
    });

    await waitFor(() => expect(hook.result.current.error).toMatch(/Could not confirm web\.list/));
    expect(send).toHaveBeenCalledTimes(3);
    // No fetch can prove a late commit is not coming, so the saved value does not replace the edit.
    expect(listOf(hook)).toEqual(["b"]);
  });

  it("builds the next edit on an unresolved one, so a late commit cannot restore a removal", async () => {
    const hook = await seed("main", ["a", "b", "c"]);
    // Every send reports an unknown outcome and every fetch still shows the old list.
    vi.mocked(fetchSettings).mockResolvedValue(plugins(["a", "b", "c"]));
    await act(async () => {
      await saveField("main", "web", "list", ["b", "c"], async () => "uncertain");
    });
    await waitFor(() => expect(hook.result.current.error).toMatch(/showing your value/));
    expect(listOf(hook)).toEqual(["b", "c"]);

    // The delayed commit lands, then the user removes `b`: the payload keeps `a` removed.
    const sent: unknown[] = [];
    const next = (listOf(hook) ?? []).filter((x) => x !== "b");
    await act(async () => {
      await saveField("main", "web", "list", next, async () => {
        vi.mocked(fetchSettings).mockResolvedValue(plugins(next as string[]));
        sent.push(next);
        return "committed";
      });
    });
    expect(sent).toEqual([["c"]]);
    expect(listOf(hook)).toEqual(["c"]);
  });

  it("drops a GET that started before an edit", async () => {
    const hook = await seed("main", ["a", "b", "c"]);
    const stale = deferred<Record<string, unknown>>();
    vi.mocked(fetchSettings).mockReturnValueOnce(stale.promise);
    loadSettings("main");

    const held = deferred<SaveOutcome>();
    void saveField("main", "web", "list", ["b", "c"], () => held.promise);
    await act(async () => stale.resolve(plugins(["a", "b", "c"])));
    expect(listOf(hook)).toEqual(["b", "c"]);

    await act(async () => held.resolve("committed"));
    expect(listOf(hook)).toEqual(["b", "c"]);
  });

  it("applies a GET only to the profile it was requested for", async () => {
    const mainHook = await seed("main", ["m"]);
    const slow = deferred<Record<string, unknown>>();
    vi.mocked(fetchSettings).mockReturnValueOnce(slow.promise);
    loadSettings("work");
    const workHook = renderHook(() => useProfileSettings("work"));
    expect(workHook.result.current.settings).toBeNull();

    await act(async () => slow.resolve(plugins(["w"])));
    expect(listOf(workHook)).toEqual(["w"]);
    expect(listOf(mainHook)).toEqual(["m"]);
  });

  it("shows an accepted global plugin edit to another profile before its GET lands", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce(pluginSettings(["a", "b", "c"]));
    loadSettings("B");
    const b = renderHook(() => useProfileSettings("B"));
    await waitFor(() => expect(pluginList(b)).toEqual(["a", "b", "c"]));
    vi.mocked(fetchSettings).mockResolvedValueOnce(pluginSettings(["a", "b", "c"]));
    loadSettings("A");
    const a = renderHook(() => useProfileSettings("A"));
    await waitFor(() => expect(pluginList(a)).toEqual(["a", "b", "c"]));

    await act(async () => {
      await saveField("A", "plugin:x", "list", ["b", "c"], async () => "committed");
    });

    // Back on B with its GET held, removing `b` must not restore the removal of `a`.
    const held = deferred<Record<string, unknown>>();
    vi.mocked(fetchSettings)
      .mockReturnValueOnce(held.promise)
      .mockResolvedValue(pluginSettings(["c"]));
    loadSettings("B");
    expect(pluginList(b)).toEqual(["b", "c"]);
    const sendB = vi.fn(async (): Promise<SaveOutcome> => "committed");
    await act(async () => {
      await saveField(
        "B",
        "plugin:x",
        "list",
        (pluginList(b) ?? []).filter((x) => x !== "b"),
        sendB,
      );
    });
    expect(pluginList(b)).toEqual(["c"]);
    await act(async () => held.resolve(pluginSettings(["a", "b", "c"])));
    expect(pluginList(b)).toEqual(["c"]);
  });

  it("keeps a plugin silenced under one profile when another profile silences the next", async () => {
    const muted = (ids: string[]) => ({ web: { notify_muted_plugins: ids } });
    const shown = () => renderHook(() => useProfileSettings("B")).result.current.settings;
    for (const profile of ["A", "B"]) {
      vi.mocked(fetchSettings).mockResolvedValueOnce(muted([]));
      await act(async () => void (await loadSettings(profile)));
    }

    // The refetches stay out, so B shows what it has cached.
    await act(async () => {
      await saveField("A", "web", "notify_muted_plugins", ["acme.desks"], async () => "committed");
    });
    expect(shown()).toEqual(muted(["acme.desks"]));
  });

  it("changes only the plugins switched here in a list another window has saved since", async () => {
    let saved: string[] = [];
    vi.mocked(fetchSettings).mockImplementation(async () => ({ web: { notify_muted_plugins: saved } }));
    const store = async (value: unknown): Promise<SaveOutcome> => {
      const { add, remove } = value as { add: string[]; remove: string[] };
      saved = [...saved.filter((id) => !remove.includes(id)), ...add];
      return "committed";
    };
    await act(async () => void (await loadSettings("A")));
    const { result } = renderHook(() => useProfileSettings("A"));
    const shown = () => (result.current.settings?.web as { notify_muted_plugins: string[] }).notify_muted_plugins;

    saved = ["acme.build"];
    await act(async () => void (await saveField("A", "web", "notify_muted_plugins", ["acme.desks"], store)));
    expect(saved).toEqual(["acme.build", "acme.desks"]);
    await waitFor(() => expect(shown()).toEqual(saved));

    // The other window lets build notify again; this one does the same for desks before it knows.
    saved = ["acme.desks"];
    await act(async () => void (await saveField("A", "web", "notify_muted_plugins", ["acme.build"], store)));
    expect(saved).toEqual([]);
  });

  it("sends a queued mute together with the unsettled one before it, also when that is rejected", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ web: { notify_muted_plugins: ["acme.old"] } });
    await act(async () => void (await loadSettings("A")));
    const held = deferred<SaveOutcome>();
    const send = vi.fn<(value: unknown) => Promise<SaveOutcome>>();
    send.mockReturnValueOnce(held.promise).mockResolvedValueOnce("committed");

    const first = saveField("A", "web", "notify_muted_plugins", ["acme.old", "acme.desks"], send);
    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    const second = saveField("A", "web", "notify_muted_plugins", ["acme.desks"], send);
    held.resolve("rejected");
    await act(async () => void (await Promise.all([first, second])));
    expect(send.mock.calls).toEqual([
      [{ add: ["acme.desks"], remove: [] }],
      [{ add: ["acme.desks"], remove: ["acme.old"] }],
    ]);
  });

  it("settles overlapping rejected global edits back to the server value, one mirror at a time", async () => {
    const b = await seedPluginProfile("B", ["a", "b", "c"]);
    await seedPluginProfile("A", ["a", "b", "c"]);
    vi.mocked(fetchSettings).mockResolvedValue(pluginSettings(["a", "b", "c"]));
    const first = deferred<SaveOutcome>();
    const second = deferred<SaveOutcome>();
    await act(async () => {
      void saveField("A", "plugin:x", "list", ["b", "c"], () => first.promise);
      void saveField("A", "plugin:x", "list", ["c"], () => second.promise);
    });
    expect(pluginList(b)).toEqual(["c"]);

    // The first rejection does not own B's mirror any more, so the second edit still shows.
    await act(async () => first.resolve("rejected"));
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledTimes(3));
    expect(pluginList(b)).toEqual(["c"]);

    await act(async () => second.resolve("rejected"));
    await waitFor(() => expect(pluginList(b)).toEqual(["a", "b", "c"]));
  });
  it("does not resend another profile's older unconfirmed edit over a newer global one", async () => {
    const b = await seedPluginProfile("B", ["a", "b", "c"]);
    await seedPluginProfile("A", ["a", "b", "c"]);
    const reconcile = deferred<Record<string, unknown>>();
    // Only B's first fetch is held; A refetches too once B's edit settles.
    let heldB = false;
    vi.mocked(fetchSettings).mockImplementation((profile?: string) => {
      if (profile !== "B" || heldB) return Promise.resolve(pluginSettings(["c"]));
      heldB = true;
      return reconcile.promise;
    });
    const sendB = vi.fn(async (): Promise<SaveOutcome> => "uncertain");
    await act(async () => {
      await saveField("B", "plugin:x", "list", ["a", "b"], sendB);
    });

    // A's newer edit commits while B's reconcile GET is still out.
    await act(async () => {
      await saveField("A", "plugin:x", "list", ["c"], async () => "committed");
    });
    await act(async () => reconcile.resolve(pluginSettings(["a", "b", "c"])));
    await waitFor(() => expect(pluginList(b)).toEqual(["c"]));
    expect(sendB).toHaveBeenCalledTimes(1);
  });

  it("does not send a queued global edit once another profile's newer one was mirrored in", async () => {
    const b = await seedPluginProfile("B", ["a", "b", "c"]);
    await seedPluginProfile("A", ["a", "b", "c"]);
    vi.mocked(fetchSettings).mockResolvedValue(pluginSettings(["c"]));
    const unrelated = deferred<SaveOutcome>();
    const sendX = vi.fn(async (): Promise<SaveOutcome> => "committed");
    await act(async () => {
      void saveField("B", "web", "other", 1, () => unrelated.promise);
      void saveField("B", "plugin:x", "list", ["a", "b"], sendX);
    });

    await act(async () => {
      await saveField("A", "plugin:x", "list", ["c"], async () => "committed");
    });
    await act(async () => unrelated.resolve("committed"));
    await waitFor(() => expect(pluginList(b)).toEqual(["c"]));
    expect(sendX).not.toHaveBeenCalled();
  });

  it("drops a GET already in flight for a profile when another profile's global edit is mirrored", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce(pluginSettings(["a", "b", "c"]));
    loadSettings("B");
    const b = renderHook(() => useProfileSettings("B"));
    await waitFor(() => expect(pluginList(b)).toEqual(["a", "b", "c"]));
    vi.mocked(fetchSettings).mockResolvedValueOnce(pluginSettings(["a", "b", "c"]));
    loadSettings("A");
    const a = renderHook(() => useProfileSettings("A"));
    await waitFor(() => expect(pluginList(a)).toEqual(["a", "b", "c"]));

    // B's GET is out, and B itself never saves, before A's edit is mirrored into it.
    const stale = deferred<Record<string, unknown>>();
    vi.mocked(fetchSettings)
      .mockReturnValueOnce(stale.promise)
      .mockResolvedValue(pluginSettings(["b", "c"]));
    loadSettings("B");
    const held = deferred<SaveOutcome>();
    void saveField("A", "plugin:x", "list", ["b", "c"], () => held.promise);
    const before = vi.mocked(fetchSettings).mock.calls.length;
    await act(async () => stale.resolve(pluginSettings(["a", "b", "c"])));

    await waitFor(() => expect(pluginList(b)).toEqual(["b", "c"]));
    expect(vi.mocked(fetchSettings).mock.calls.length).toBeGreaterThan(before);
  });

  it("keeps pending global skill sharing visible over another profile's stale GET, then reconciles", async () => {
    const settings = (enabled: boolean) => ({ skills: { auto_propagate: enabled } });
    for (const profile of ["A", "B"]) {
      vi.mocked(fetchSettings).mockResolvedValueOnce(settings(false));
      await act(async () => void (await loadSettings(profile)));
    }
    const b = renderHook(() => useProfileSettings("B"));
    const held = deferred<SaveOutcome>();
    let save!: Promise<boolean>;
    act(() => {
      save = saveField("A", "skills", "auto_propagate", true, () => held.promise);
    });
    vi.mocked(fetchSettings).mockResolvedValueOnce(settings(false));
    await act(async () => void (await loadSettings("B")));
    expect(b.result.current.settings).toEqual(settings(true));

    vi.mocked(fetchSettings).mockResolvedValue(settings(true));
    await act(async () => {
      held.resolve("committed");
      await save;
    });
    await waitFor(() => expect(b.result.current.settings).toEqual(settings(true)));
    await act(async () => void (await loadSettings("B")));
    expect(b.result.current.settings).toEqual(settings(true));
  });

  it("shows a failed save's error while the refresh stalls", async () => {
    const a = await seed("A", ["a"]);
    act(() => void trackSave("A", async () => "Not removed"));
    await waitFor(() => expect(a.result.current.error).toBe("Not removed"));
  });

  it("drops a failed save's error once a newer save went through", async () => {
    const a = await seed("A", ["a"]);
    vi.mocked(fetchSettings).mockResolvedValue(plugins([]));
    const first = deferred<string | null>();
    const second = deferred<string | null>();
    const saves = [trackSave("A", () => first.promise), trackSave("A", () => second.promise)];
    await act(async () => {
      first.resolve("Not removed");
      await Promise.resolve();
      second.resolve(null);
      await Promise.all(saves);
    });
    expect(a.result.current.error).toBeNull();
    expect(listOf(a)).toEqual([]);
  });
});
