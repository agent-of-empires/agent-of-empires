// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";

import { UpdateBanner } from "../UpdateBanner";
import type { InstallMethod } from "../../lib/api";
import { useUpdateBanner } from "../../hooks/useUpdateBanner";
import type { UpdateStatus } from "../../lib/api";

const fetchUpdateStatus = vi.fn();

vi.mock("../../lib/api", () => ({
  fetchUpdateStatus: (...args: unknown[]) => fetchUpdateStatus(...args),
}));

function makeStatus(overrides?: Partial<UpdateStatus>): UpdateStatus {
  return {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "1.1.0",
    update_available: true,
    release_url: "https://example.com/releases/1.1.0",
    error: null,
    dismissed_version: null,
    ...overrides,
  };
}

beforeEach(() => {
  fetchUpdateStatus.mockReset();
});

afterEach(() => {
  cleanup();
});

function Banner() {
  const update = useUpdateBanner();
  return update && <UpdateBanner status={update.status} onDismiss={update.dismiss} />;
}

describe("UpdateBanner", () => {
  it("says how to update for each install method, with a copy target per command", () => {
    const restart = "aoe serve --restart";
    const cargo = "cargo install --git https://github.com/agent-of-empires/agent-of-empires aoe";
    const nix = "nix run github:agent-of-empires/agent-of-empires";
    const instruction = (command: string) => `On the machine running AoE, run ${command}`;
    // (install_method, update_command, first line after the version, second line, commands with a copy button)
    const cases: [InstallMethod | undefined, string | undefined, string, string | null, string[]][] = [
      [
        "homebrew",
        "aoe update",
        instruction("aoe update"),
        "then run aoe serve --restart or restart it through your service manager",
        ["aoe update", restart],
      ],
      // #5514: `aoe update` asks about the restart itself on a release install.
      ["release", "aoe update", instruction("aoe update"), null, ["aoe update"]],
      [
        "cargo",
        cargo,
        instruction(cargo),
        "then run aoe serve --restart or restart it through your service manager",
        [cargo, restart],
      ],
      [
        "nix",
        nix,
        `${instruction(nix)} or rebuild your flake input`,
        "then run aoe serve --restart or restart it through your service manager",
        [nix, restart],
      ],
      // #5514: an unknown install gets just the command; `aoe update` prints its own steps.
      ["unknown", "aoe update", "Run aoe update on the machine running AoE.", null, ["aoe update"]],
      // A Daemon older than the field.
      [undefined, undefined, "Run aoe update on the machine running AoE.", null, ["aoe update"]],
    ];
    for (const [install_method, update_command, first, second, commands] of cases) {
      const { container, unmount } = render(
        <UpdateBanner
          status={makeStatus({ install_method, update_command, release_url: null })}
          onDismiss={() => {}}
        />,
      );
      // Each line's pieces are flex items, so join them the way they read.
      const lines = Array.from(container.querySelectorAll("[data-banner-line]")).map((line) =>
        Array.from(line.children, (piece) => piece.textContent).join(" "),
      );
      const label = String(install_method);
      expect(lines[0], label).toBe(`Update available: v1.0.0 → v1.1.0 ${first}`);
      expect(lines[1] ?? null, label).toBe(second);
      const copies = Array.from(container.querySelectorAll("button[aria-label^='Copy ']")).map((b) =>
        b.getAttribute("aria-label"),
      );
      expect(copies, label).toEqual(commands.map((c) => `Copy ${c}`));
      unmount();
    }
  });

  // "off" mode has no separate client path: the server reports update_available: false, so only "auto" is
  // special-cased here.
  it.each([
    ["no update is available", { update_available: false }],
    ["auto mode handles the install", { update_check_mode: "auto" }],
    ["the version was already dismissed server-side", { dismissed_version: "1.1.0" }],
  ] as [string, Partial<UpdateStatus>][])("renders nothing when %s", async (_name, overrides) => {
    fetchUpdateStatus.mockResolvedValue(makeStatus(overrides));
    const { container } = render(<Banner />);
    await waitFor(() => expect(fetchUpdateStatus).toHaveBeenCalled());
    expect(container.querySelector('[aria-label^="Update available"]')).toBeNull();
  });

  it("a poll pending past 15s is abandoned, keeps the offer, and the hourly cadence resumes", async () => {
    vi.useFakeTimers();
    // Native AbortSignal.timeout ignores fake timers; route it through the faked setTimeout.
    vi.spyOn(AbortSignal, "timeout").mockImplementation((ms) => {
      const controller = new AbortController();
      setTimeout(() => controller.abort(), ms);
      return controller.signal;
    });
    try {
      fetchUpdateStatus.mockResolvedValueOnce(makeStatus());
      render(<Banner />);
      await act(() => vi.advanceTimersByTimeAsync(0));
      expect(screen.getByRole("status", { name: /^Update available/ })).toBeTruthy();

      // The newest poll never answers; only the request deadline settles it (as null, like fetchJson).
      fetchUpdateStatus.mockImplementationOnce(
        (init?: RequestInit) => new Promise((resolve) => init?.signal?.addEventListener("abort", () => resolve(null))),
      );
      fetchUpdateStatus.mockResolvedValue(makeStatus());
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      expect(fetchUpdateStatus).toHaveBeenCalledTimes(2);

      await act(() => vi.advanceTimersByTimeAsync(15_000));
      expect(screen.getByRole("status", { name: /^Update available/ })).toBeTruthy();
      await act(() => vi.advanceTimersByTimeAsync(60 * 60_000));
      expect(fetchUpdateStatus).toHaveBeenCalledTimes(3);
    } finally {
      vi.restoreAllMocks();
      vi.useRealTimers();
    }
  });
});
