// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import type { ServerAbout, UpdateStatus } from "../../lib/api";
import type { InstallHint } from "../../lib/platform";
import type { PushHealth } from "../../lib/pushHealth";
import { setServerDown } from "../../lib/connectionState";
import type { ConnectionBannerState } from "../../hooks/useConnectionBanner";

const fetchUpdateStatus = vi.fn();
const fetchAbout = vi.fn();
vi.mock("../../lib/api", () => ({
  fetchUpdateStatus: (...args: unknown[]) => fetchUpdateStatus(...args),
  fetchAbout: (...args: unknown[]) => fetchAbout(...args),
  dismissUpdate: () => Promise.resolve(true),
  fetchSandboxImageStatus: () => Promise.resolve(null),
}));

let pushHealth: PushHealth = "healthy";
vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({ state: { kind: "off" }, health: pushHealth, enable: vi.fn() }),
}));

// Null means the real hook runs.
let forced: {
  connection: ConnectionBannerState | null;
  dashboard: boolean;
  update: boolean;
  sandbox?: boolean;
} | null = null;
vi.mock("../../hooks/useConnectionBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useConnectionBanner")>();
  return { ...mod, useConnectionBanner: () => (forced ? forced.connection : mod.useConnectionBanner()) };
});
vi.mock("../../hooks/useDashboardUpdate", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useDashboardUpdate")>();
  return {
    ...mod,
    useDashboardUpdate: () => (forced ? (forced.dashboard ? "1.22.3" : null) : mod.useDashboardUpdate()),
  };
});
vi.mock("../../hooks/useUpdateBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useUpdateBanner")>();
  return {
    ...mod,
    useUpdateBanner: () =>
      forced ? (forced.update ? { status: status(), dismiss: () => {} } : null) : mod.useUpdateBanner(),
  };
});

vi.mock("../../hooks/useSandboxImageBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useSandboxImageBanner")>();
  return {
    ...mod,
    useSandboxImageBanner: () =>
      forced
        ? {
            view: forced.sandbox ? { kind: "available", image: "img", onUpdate: () => {}, onDismiss: () => {} } : null,
            running: null,
          }
        : mod.useSandboxImageBanner(),
  };
});

let hint: InstallHint | null = null;
vi.mock("../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/platform")>()),
  installHint: () => hint,
}));

import { BannerStack as Stack } from "../BannerStack";
import { SandboxImageProvider } from "../SandboxImageProvider";

function BannerStack(props: Partial<Parameters<typeof Stack>[0]>) {
  return (
    <SandboxImageProvider>
      <Stack onRetryConnection={() => {}} {...props} />
    </SandboxImageProvider>
  );
}

function status(overrides?: Partial<UpdateStatus>): UpdateStatus {
  return {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "1.1.0",
    update_available: true,
    release_url: null,
    error: null,
    dismissed_version: null,
    ...overrides,
  };
}

function about(webBuildId: string): ServerAbout {
  return { web_build_id: webBuildId } as ServerAbout;
}

const NAMES: [RegExp, string][] = [
  [/Daemon unreachable/, "disconnected"],
  [/server's settings/, "server settings"],
  [/Dashboard updated/, "dashboard updated"],
  [/Reconnected/, "reconnected"],
  [/Sandbox image/, "sandbox image"],
  [/Update available/, "update available"],
  [/Notifications stopped/, "push"],
  [/Get notifications on this device/, "install"],
];

function shown(container: HTMLElement): string[] {
  // Top-level banners only; a banner's own copy feedback is a status region inside it.
  const top =
    ':scope > [role="alert"], :scope > [role="status"], :scope > [role="region"], :scope > [data-testid="sandbox-image-banner"]';
  return Array.from(container.querySelectorAll(top)).map((el) => {
    const text = `${el.getAttribute("aria-label") ?? ""} ${el.textContent ?? ""}`;
    return NAMES.find(([re]) => re.test(text))?.[1] ?? text;
  });
}

beforeEach(() => {
  const script = document.createElement("script");
  script.type = "module";
  script.src = "/assets/index-PageBuild.js";
  document.head.appendChild(script);
  fetchUpdateStatus.mockReset();
  fetchAbout.mockReset();
  pushHealth = "healthy";
  forced = null;
  hint = null;
  setServerDown(false);
});

afterEach(() => {
  cleanup();
  setServerDown(false);
  document.head.querySelectorAll("script").forEach((s) => s.remove());
});

describe("BannerStack", () => {
  it("puts the install banner last, and hides it while Disconnected or during the tour", () => {
    // (connection, tour running, banners top to bottom)
    const cases: [ConnectionBannerState | null, boolean, string[]][] = [
      [null, false, ["push", "install"]],
      ["reconnected", false, ["reconnected", "push", "install"]],
      [null, true, ["push"]],
      ["down", false, ["disconnected"]],
    ];
    hint = "push";
    pushHealth = "revoked";
    for (const [connection, tourActive, want] of cases) {
      forced = { connection, dashboard: false, update: false, sandbox: false };
      const { container, unmount } = render(<BannerStack tourActive={tourActive} />, { wrapper: MemoryRouter });
      expect(shown(container), JSON.stringify({ connection, tourActive })).toEqual(want);
      unmount();
    }
  });

  it("shows one connection or update banner, most urgent first, and push only while connected", () => {
    // (connection, dashboard updated, update available, sandbox image, push unhealthy, banners top to bottom)
    const cases: [ConnectionBannerState | null, boolean, boolean, boolean, boolean, string[]][] = [
      [null, false, false, false, false, []],
      [null, false, true, false, true, ["update available", "push"]],
      // The sandbox image banner waits behind the AoE update, as in the TUI.
      [null, false, true, true, false, ["update available"]],
      [null, false, false, true, true, ["sandbox image", "push"]],
      ["down", true, true, true, true, ["disconnected"]],
      ["reconnected", false, true, false, true, ["reconnected", "push"]],
      ["reconnected", true, true, false, false, ["dashboard updated"]],
      [null, true, true, true, true, ["dashboard updated", "push"]],
    ];
    for (const [connection, dashboard, update, sandbox, pushUnhealthy, want] of cases) {
      forced = { connection, dashboard, update, sandbox };
      pushHealth = pushUnhealthy ? "revoked" : "healthy";
      const { container, unmount } = render(<BannerStack />);
      expect(shown(container), JSON.stringify({ connection, dashboard, update, sandbox, pushUnhealthy })).toEqual(want);
      unmount();
    }
  });

  it("puts the server settings notice under Disconnected and over the rest, and Retry asks again", () => {
    // (connection, banners top to bottom)
    const cases: [ConnectionBannerState | null, string[]][] = [
      ["down", ["disconnected"]],
      [null, ["server settings", "push"]],
      ["reconnected", ["server settings", "push"]],
    ];
    const retry = vi.fn();
    for (const [connection, want] of cases) {
      forced = { connection, dashboard: true, update: true, sandbox: true };
      pushHealth = "revoked";
      const { container, unmount } = render(<BannerStack onRetryServerSettings={retry} />);
      expect(shown(container), String(connection)).toEqual(want);
      unmount();
    }
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    render(<BannerStack onRetryServerSettings={retry} />);
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(retry).toHaveBeenCalledTimes(1);
  });

  it("passes the Disconnected banner's Try again to its handler, and leaves a returning network to the poll", () => {
    try {
      forced = { connection: "down", dashboard: false, update: false, sandbox: false };
      let online = false;
      vi.spyOn(navigator, "onLine", "get").mockImplementation(() => online);
      const retry = vi.fn();
      render(<BannerStack onRetryConnection={retry} />);
      fireEvent.click(screen.getByRole("button", { name: "Try again" }));
      expect(retry).toHaveBeenCalledTimes(1);
      // useSessions retries on online itself; the banner adding its own would read twice.
      online = true;
      act(() => window.dispatchEvent(new Event("online")));
      expect(retry).toHaveBeenCalledTimes(1);
    } finally {
      vi.restoreAllMocks();
    }
  });

  it("re-checks both updates once on reconnect, and a new bundle replaces the stale offer", async () => {
    fetchUpdateStatus.mockResolvedValue(status());
    fetchAbout.mockResolvedValue(about("index-PageBuild.js"));
    const { container } = render(<BannerStack />);
    await screen.findByRole("status", { name: /Update available/ });
    expect([fetchUpdateStatus.mock.calls.length, fetchAbout.mock.calls.length]).toEqual([1, 1]);

    act(() => setServerDown(true));
    expect(shown(container)).toEqual(["disconnected"]);

    // The Daemon restarted into the update: the offer is gone and the bundle changed. The reconnect lands
    // inside the about check's 30 s throttle, so only the forced re-check can see it.
    fetchUpdateStatus.mockResolvedValue(status({ update_available: false }));
    fetchAbout.mockResolvedValue(about("index-NewerBuild.js"));
    act(() => setServerDown(false));
    await screen.findByRole("status", { name: "Dashboard update available" });
    await waitFor(() => expect(fetchUpdateStatus).toHaveBeenCalledTimes(2));
    expect(fetchAbout).toHaveBeenCalledTimes(2);
    expect(shown(container)).toEqual(["dashboard updated"]);
  });
});
