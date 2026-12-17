// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { useSettingsCommands } from "../useSettingsCommands";
import type { SettingsFieldDescriptor, SettingsWidget, SettingsWebWritePolicy } from "../../lib/types";

vi.mock("../../lib/api", () => ({
  getSettingsSchema: vi.fn(),
  fetchProfiles: vi.fn(),
  fetchSettings: vi.fn(),
  updateSettings: vi.fn(),
}));
vi.mock("../../lib/toastBus", () => ({
  reportInfo: vi.fn(),
  reportError: vi.fn(),
}));

import { fetchProfiles, fetchSettings, getSettingsSchema, updateSettings } from "../../lib/api";

function field(
  section: string,
  name: string,
  widget: SettingsWidget,
  web_write: SettingsWebWritePolicy,
  profile_overridable = true,
  web_tab?: string,
): SettingsFieldDescriptor {
  return {
    section,
    field: name,
    category: section,
    label: `${section}.${name}`,
    description: "",
    widget,
    web_write,
    profile_overridable,
    validation: { rule: "none" },
    advanced: false,
    web_tab,
  };
}

const SCHEMA: SettingsFieldDescriptor[] = [
  field("session", "live_send", { kind: "toggle" }, { policy: "allow" }, true),
  field("worktree", "auto_cleanup", { kind: "toggle" }, { policy: "allow" }, false),
  field("skills", "auto_propagate", { kind: "toggle" }, { policy: "requires_elevation", reason: "x" }),
  field("acp", "replay", { kind: "select", options: [] }, { policy: "allow" }),
  field("session", "secret", { kind: "toggle" }, { policy: "local_only", reason: "x" }),
  field("telemetry", "enabled", { kind: "toggle" }, { policy: "allow" }, false),
  field("web", "auto_open_diff_pane", { kind: "toggle" }, { policy: "allow" }, false, "panels"),
  field("web", "mobile_key_bar", { kind: "select", options: [] }, { policy: "allow" }, false, "terminal"),
  field("serve", "funnel_port", { kind: "text" }, { policy: "allow" }),
  field("plugin:demo", "api_url", { kind: "text" }, { policy: "allow" }),
  field("status_hooks", "on_idle", { kind: "text" }, { policy: "allow" }),
];

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(getSettingsSchema).mockResolvedValue(SCHEMA);
  vi.mocked(fetchProfiles).mockResolvedValue([{ name: "main", is_default: true }]);
  vi.mocked(fetchSettings).mockResolvedValue({
    session: { live_send: false },
    worktree: { auto_cleanup: true },
  } as never);
  vi.mocked(updateSettings).mockResolvedValue("committed");
});

async function render(overrides: Partial<Parameters<typeof useSettingsCommands>[0]> = {}) {
  const onOpenSettingsTab = vi.fn();
  const hook = renderHook((args: Parameters<typeof useSettingsCommands>[0]) => useSettingsCommands(args), {
    initialProps: { open: true, readOnly: false, onOpenSettingsTab, ...overrides },
  });
  await waitFor(() => expect(hook.result.current.length).toBe(9));
  const action = (id: string) => hook.result.current.find((a) => a.id === id);
  await waitFor(() =>
    expect(action("setting:worktree.auto_cleanup")?.subtitle).toBe(
      overrides.readOnly ? "Opens settings · Worktrees" : "On · Global",
    ),
  );
  return { ...hook, onOpenSettingsTab, action };
}

describe("useSettingsCommands", () => {
  it("opens settings while values load and toggles only the loaded value", async () => {
    let resolveSettings!: (value: Awaited<ReturnType<typeof fetchSettings>>) => void;
    vi.mocked(fetchSettings).mockReturnValueOnce(
      new Promise((resolve) => {
        resolveSettings = resolve;
      }),
    );
    const onOpenSettingsTab = vi.fn();
    const { result } = renderHook(() => useSettingsCommands({ open: true, readOnly: false, onOpenSettingsTab }));
    const toggle = () => result.current.find((action) => action.id === "setting:worktree.auto_cleanup");
    await waitFor(() => expect(toggle()).toBeDefined());
    expect(toggle()?.subtitle).toBe("Opens settings · Worktrees");
    toggle()?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("worktrees");
    expect(updateSettings).not.toHaveBeenCalled();

    await act(async () => resolveSettings({ worktree: { auto_cleanup: true } } as never));
    await waitFor(() => expect(toggle()?.subtitle).toBe("On · Global"));
    toggle()?.perform();
    await waitFor(() => expect(updateSettings).toHaveBeenCalledWith({ worktree: { auto_cleanup: false } }));
  });

  it("keeps direct toggles for sections without a tab and skips their other fields", async () => {
    vi.mocked(getSettingsSchema).mockResolvedValue([
      field("status_hooks", "enabled", { kind: "toggle" }, { policy: "allow" }, false),
      field("status_hooks", "on_idle", { kind: "text" }, { policy: "allow" }),
    ]);
    vi.mocked(fetchSettings).mockResolvedValue({ status_hooks: { enabled: true } } as never);
    const { result } = renderHook(() =>
      useSettingsCommands({ open: true, readOnly: false, onOpenSettingsTab: vi.fn() }),
    );
    await waitFor(() => expect(result.current.map((a) => a.id)).toEqual(["setting:status_hooks.enabled"]));
    expect(result.current[0].subtitle).toBe("On · Global");
  });

  it.each([
    [
      "linux",
      [
        "setting:systemd.enabled",
        "setting:systemd.slice",
        "setting:session.prevent_sleep_when_active",
        "setting:tmux.mouse",
      ],
    ],
    ["macos", ["setting:session.prevent_sleep_when_active", "setting:tmux.mouse"]],
    [undefined, ["setting:session.prevent_sleep_when_active", "setting:tmux.mouse"]],
  ])("for a Daemon on %s, leaves out only the fields of a Linux-only section", async (daemonPlatform, ids) => {
    vi.mocked(getSettingsSchema).mockResolvedValue([
      field("systemd", "enabled", { kind: "toggle" }, { policy: "allow" }, false),
      field("systemd", "slice", { kind: "text" }, { policy: "allow" }),
      // On the same page as the systemd section, outside it.
      field("session", "prevent_sleep_when_active", { kind: "toggle" }, { policy: "allow" }, false, "idle-and-sleep"),
      field("tmux", "mouse", { kind: "toggle" }, { policy: "allow" }, false),
    ]);
    vi.mocked(fetchSettings).mockResolvedValue({
      systemd: { enabled: true },
      session: { prevent_sleep_when_active: false },
      tmux: { mouse: false },
    } as never);
    const { result } = renderHook(() =>
      useSettingsCommands({ open: true, readOnly: false, daemonPlatform, onOpenSettingsTab: vi.fn() }),
    );
    await waitFor(() =>
      expect(result.current.find((a) => a.id === "setting:tmux.mouse")?.subtitle).toBe("Off · Global"),
    );
    expect(result.current.map((a) => a.id)).toEqual(ids);
  });

  it("generates one Settings entry per writable field, omitting local_only", async () => {
    const { result } = await render();
    const ids = result.current.map((a) => a.id);
    expect(ids).toContain("setting:session.live_send");
    expect(ids).toContain("setting:worktree.auto_cleanup");
    expect(ids).toContain("setting:skills.auto_propagate");
    expect(ids).toContain("setting:acp.replay");
    expect(ids).not.toContain("setting:session.secret");
    expect(result.current.every((a) => a.group === "Settings")).toBe(true);
  });

  it("does not reuse cached values while refreshing or reopening for another profile", async () => {
    for (const reopen of [false, true]) {
      const { action, rerender, unmount, onOpenSettingsTab } = await render();
      const fetchCount = vi.mocked(fetchSettings).mock.calls.length;
      let resolveSettings!: (value: Awaited<ReturnType<typeof fetchSettings>>) => void;
      vi.mocked(fetchSettings).mockReturnValueOnce(
        new Promise((resolve) => {
          resolveSettings = resolve;
        }),
      );
      vi.mocked(fetchProfiles).mockResolvedValueOnce([{ name: "alternate", is_default: true }]);
      if (reopen) {
        rerender({ open: false, readOnly: false, onOpenSettingsTab });
        rerender({ open: true, readOnly: false, onOpenSettingsTab });
      } else {
        action("setting:worktree.auto_cleanup")?.perform();
      }
      await waitFor(() => expect(fetchSettings).toHaveBeenCalledTimes(fetchCount + 1));
      expect(fetchSettings).toHaveBeenLastCalledWith();
      expect(action("setting:session.live_send")?.subtitle).toBe("Opens settings · Defaults");
      const saveCount = vi.mocked(updateSettings).mock.calls.length;
      action("setting:session.live_send")?.perform();
      expect(onOpenSettingsTab).toHaveBeenCalledWith("defaults");
      expect(updateSettings).toHaveBeenCalledTimes(saveCount);

      await act(async () =>
        resolveSettings({ session: { live_send: true }, worktree: { auto_cleanup: false } } as never),
      );
      await waitFor(() => expect(action("setting:session.live_send")?.subtitle).toBe("On · alternate"));
      action("setting:session.live_send")?.perform();
      await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(saveCount + 1));
      expect(updateSettings).toHaveBeenLastCalledWith({ session: { live_send: false } });
      unmount();
    }
  });

  it("opens settings for non-toggle widgets, elevation, and telemetry consent", async () => {
    const { onOpenSettingsTab, action } = await render();
    action("setting:acp.replay")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("defaults");
    action("setting:web.mobile_key_bar")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("web-terminal");
    action("setting:skills.auto_propagate")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("skills");
    action("setting:telemetry.enabled")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("usage-data");
    action("setting:serve.funnel_port")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("updates");
    action("setting:plugin:demo.api_url")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("plugins");
    expect(action("setting:status_hooks.on_idle")).toBeUndefined();
    expect(updateSettings).not.toHaveBeenCalled();
  });

  it("turns every toggle into a jump in read-only mode", async () => {
    const { onOpenSettingsTab, action } = await render({ readOnly: true });
    action("setting:session.live_send")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("defaults");
    action("setting:web.auto_open_diff_pane")?.perform();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("layout");
    expect(updateSettings).not.toHaveBeenCalled();
  });
});
