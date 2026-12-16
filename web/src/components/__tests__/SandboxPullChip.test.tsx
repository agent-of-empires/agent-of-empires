// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import type { SandboxImageStatus } from "../../lib/api";

const fetchSandboxImageStatus = vi.fn();
vi.mock("../../lib/api", () => ({
  fetchSandboxImageStatus: () => fetchSandboxImageStatus(),
  pullSandboxImage: () => Promise.resolve({ ok: true }),
  dismissSandboxImage: () => Promise.resolve(true),
  cancelSandboxImagePull: () => Promise.resolve({ ok: true }),
}));
vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({ state: { kind: "off" }, health: "healthy", enable: vi.fn() }),
}));
vi.mock("../../hooks/useConnectionBanner", () => ({ useConnectionBanner: () => null }));
vi.mock("../../hooks/useDashboardUpdate", () => ({ useDashboardUpdate: () => null }));
vi.mock("../../hooks/useUpdateBanner", () => ({ useUpdateBanner: () => null }));

import { BannerStack } from "../BannerStack";
import { SandboxImageProvider } from "../SandboxImageProvider";
import { SandboxPullChip } from "../SandboxPullChip";

function running(pull: Record<string, unknown>): SandboxImageStatus {
  return {
    image: "sb:1",
    state: "current",
    dismissed: false,
    checks_enabled: true,
    sandbox_in_use: true,
    pull: { state: "running", phase: "downloading", ...pull },
    pull_blocked: null,
    pull_command: "docker pull sb:1",
    runtime: "Docker",
  } as SandboxImageStatus;
}

function App() {
  return (
    <SandboxImageProvider>
      <SandboxPullChip />
      <BannerStack />
    </SandboxImageProvider>
  );
}

const chip = () => screen.queryByTestId("sandbox-pull-chip");
const banner = () => screen.queryByTestId("sandbox-image-banner");

async function mount(status: SandboxImageStatus) {
  fetchSandboxImageStatus.mockResolvedValue(status);
  render(<App />);
  await act(() => vi.advanceTimersByTimeAsync(0));
}

beforeEach(() => {
  vi.useFakeTimers();
  fetchSandboxImageStatus.mockReset();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("SandboxPullChip", () => {
  it("stands in for a hidden pull banner and brings it back on click", async () => {
    await mount(running({ layers_done: 3, layers_known: 7 }));
    expect(chip()).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Hide sandbox image notice" }));
    expect(banner()).toBeNull();
    const shown = screen.getByRole("button", { name: "Downloading sandbox image, 3 of 7 layers. Show details" });
    expect(shown.textContent).toBe("Image 3/7");
    fireEvent.click(shown);
    expect(banner()).not.toBeNull();
    expect(chip()).toBeNull();
  });
});
