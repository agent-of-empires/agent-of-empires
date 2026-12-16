// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import type { UpdateStatus } from "../../lib/api";
import type { PushHealth } from "../../lib/pushHealth";
import type { ConnectionBannerState } from "../../hooks/useConnectionBanner";

vi.mock("../../lib/api", () => ({
  fetchUpdateStatus: vi.fn(),
  fetchAbout: vi.fn(),
  dismissUpdate: () => Promise.resolve(true),
  fetchSandboxImageStatus: () => Promise.resolve(null),
}));

let pushHealth: PushHealth = "healthy";
vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({ state: { kind: "off" }, health: pushHealth, enable: vi.fn() }),
}));

let forced: {
  connection: ConnectionBannerState | null;
  dashboard: boolean;
  update: boolean;
  sandbox: boolean;
};
vi.mock("../../hooks/useConnectionBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useConnectionBanner")>();
  return { ...mod, useConnectionBanner: () => forced.connection };
});
vi.mock("../../hooks/useDashboardUpdate", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useDashboardUpdate")>();
  return {
    ...mod,
    useDashboardUpdate: () => (forced.dashboard ? "1.22.3" : null),
  };
});
vi.mock("../../hooks/useUpdateBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useUpdateBanner")>();
  return {
    ...mod,
    useUpdateBanner: () => (forced.update ? { status: status(), dismiss: () => {} } : null),
  };
});

vi.mock("../../hooks/useSandboxImageBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useSandboxImageBanner")>();
  return {
    ...mod,
    useSandboxImageBanner: () => ({
      view: forced.sandbox ? { kind: "available", image: "img", onUpdate: () => {}, onDismiss: () => {} } : null,
      running: null,
    }),
  };
});

vi.mock("../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/platform")>()),
  installHint: () => null,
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

function status(): UpdateStatus {
  return {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "1.1.0",
    update_available: true,
    release_url: null,
    error: null,
    dismissed_version: null,
  };
}

const NAMES: [RegExp, string][] = [
  [/Daemon unreachable/, "disconnected"],
  [/server's settings/, "server settings"],
  [/Dashboard updated/, "dashboard updated"],
  [/Reconnected/, "reconnected"],
  [/Sandbox image/, "sandbox image"],
  [/Update available/, "update available"],
  [/Notifications stopped/, "push"],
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

afterEach(() => {
  cleanup();
  pushHealth = "healthy";
});

describe("BannerStack", () => {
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
});
