// @vitest-environment jsdom
// Sandbox image banner (#4591): which state shows for a Daemon status, and the pull flow.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import type { SandboxImagePull, SandboxImageStatus } from "../../lib/api";
import {
  type Attempt,
  type BannerInputs,
  deriveBanner,
  useSandboxImageBanner,
} from "../../hooks/useSandboxImageBanner";
import { SandboxImageBanner } from "../SandboxImageBanner";

const fetchSandboxImageStatus = vi.fn();
const pullSandboxImage = vi.fn(() => Promise.resolve({ ok: true }));
const dismissSandboxImage = vi.fn(() => Promise.resolve(true));
const cancelSandboxImagePull = vi.fn((_image: string): Promise<{ ok: boolean; pull?: SandboxImagePull }> =>
  Promise.resolve({ ok: true, pull: { state: "cancelled" } }),
);
vi.mock("../../lib/api", () => ({
  fetchSandboxImageStatus: () => fetchSandboxImageStatus(),
  pullSandboxImage: () => pullSandboxImage(),
  dismissSandboxImage: (digest: string) => dismissSandboxImage(digest),
  cancelSandboxImagePull: (image: string) => cancelSandboxImagePull(image),
}));
const writeClipboard = vi.fn(() => Promise.resolve(true));
vi.mock("../../lib/clipboard", () => ({ writeClipboard: (text: string) => writeClipboard(text) }));

const IMAGE = "ghcr.io/agent-of-empires/aoe-sandbox:latest";
const DOWNLOADING = "Downloading sandbox image…";
const UPDATED = "Sandbox image updated. Applies to new Sessions.";

function status(overrides: Partial<SandboxImageStatus> = {}): SandboxImageStatus {
  return {
    image: IMAGE,
    state: "available",
    remote_digest: "sha256:new",
    dismissed: false,
    checks_enabled: true,
    sandbox_in_use: true,
    pull: { state: "idle" },
    pull_blocked: null,
    pull_command: `docker pull ${IMAGE}`,
    runtime: "Docker",
    ...overrides,
  } as SandboxImageStatus;
}

function Harness() {
  const { view } = useSandboxImageBanner();
  return view ? <SandboxImageBanner view={view} /> : null;
}

async function mount(first: SandboxImageStatus) {
  fetchSandboxImageStatus.mockResolvedValue(first);
  const utils = render(<Harness />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  return utils;
}

/** The live part: the state's words, read as a screen reader announces them. */
const banner = () => screen.queryByRole("status");
const pollAfter = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

beforeEach(() => {
  vi.useFakeTimers();
  fetchSandboxImageStatus.mockReset();
  pullSandboxImage.mockClear();
  dismissSandboxImage.mockClear();
  cancelSandboxImagePull.mockClear();
  writeClipboard.mockClear();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("SandboxImageBanner", () => {
  it("offers the configured runtime's pull command when the dashboard can't pull", async () => {
    const commands = [`docker pull ${IMAGE}`, `podman pull ${IMAGE}`, `container image pull ${IMAGE}`];
    for (const [i, pull_command] of commands.entries()) {
      const blocked = (["disabled", "read_only", "cityhall"] as const)[i];
      const { unmount } = await mount(status({ pull_blocked: blocked, pull_command }));
      expect(screen.getByText(pull_command)).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Update now" }), blocked).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: `Copy ${pull_command}` }));
      await act(() => vi.advanceTimersByTimeAsync(0));
      expect(writeClipboard).toHaveBeenLastCalledWith(pull_command);
      // The banner's own status holds only the phase, so the feedback needs a live region of its own.
      expect(screen.getAllByRole("status").map((el) => el.textContent)).toContain("Copied");
      unmount();
    }
  });

  it("pulls, shows progress, then the outcome, and polls fast only while pulling", async () => {
    await mount(status());
    fireEvent.click(screen.getByRole("button", { name: "Update now" }));
    expect(pullSandboxImage).toHaveBeenCalledTimes(1);
    expect(banner()?.textContent).toBe(DOWNLOADING);
    expect(screen.queryByRole("button", { name: /Dismiss/ })).toBeNull();

    fetchSandboxImageStatus.mockResolvedValue(status({ pull: { state: "running" } }));
    await pollAfter(0);
    fetchSandboxImageStatus.mockResolvedValue(status({ state: "current", pull: { state: "done" } } as never));
    const calls = fetchSandboxImageStatus.mock.calls.length;
    await pollAfter(2000);
    expect(fetchSandboxImageStatus.mock.calls.length).toBe(calls + 1);
    expect(banner()?.textContent).toBe(UPDATED);

    // Back to the hourly cadence once the pull is over.
    await pollAfter(2000);
    expect(fetchSandboxImageStatus.mock.calls.length).toBe(calls + 1);
    fireEvent.click(screen.getByRole("button", { name: "Dismiss sandbox image notice" }));
    expect(banner()).toBeNull();
  });

  it("stops standing in for an unseen pull when the Update now reply never comes", async () => {
    await mount(status());
    // The reply never settles, and no status ever catches the pull running.
    pullSandboxImage.mockImplementationOnce(() => new Promise(() => {}));
    fireEvent.click(screen.getByRole("button", { name: "Update now" }));
    fetchSandboxImageStatus.mockResolvedValue(status({ state: "current", pull: { state: "done" } } as never));
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(0);
    });
    await pollAfter(20_000);
    expect(banner()?.textContent).toBe(DOWNLOADING);
    // Past the cap, the Daemon's own status is believed: the pull finished.
    await pollAfter(12_000);
    expect(banner()?.textContent).toBe(UPDATED);
  });

  it("explains why on request and dismisses by the remote digest", async () => {
    await mount(status());
    const why = screen.getByRole("button", { name: "Why?" });
    const text = screen.getByText(/Sandboxed Sessions run in the current image/);
    expect(text.closest("[hidden]")).not.toBeNull();
    fireEvent.click(why);
    expect(text.closest("[hidden]")).toBeNull();
    fireEvent.keyDown(why, { key: "Escape" });
    expect(text.closest("[hidden]")).not.toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Dismiss sandbox image notice" }));
    expect(dismissSandboxImage).toHaveBeenCalledWith("sha256:new");
    expect(banner()).toBeNull();
  });
});

describe("SandboxImageBanner cancel (#5751)", () => {
  const running = (pull: Partial<Extract<SandboxImagePull, { state: "running" }>> = {}) =>
    status({ state: "current", pull: { state: "running", ...pull } });

  it("cancels in one click, then offers Update now from the cancelled outcome", async () => {
    let answer!: (r: { ok: boolean; pull?: SandboxImagePull }) => void;
    cancelSandboxImagePull.mockReturnValueOnce(new Promise((r) => (answer = r)));
    await mount(running({ layers_done: 1, layers_known: 7 }));
    const cancel = screen.getByRole("button", { name: "Cancel" }) as HTMLButtonElement;
    fireEvent.click(cancel);
    expect(cancelSandboxImagePull).toHaveBeenCalledOnce();
    expect(cancel.disabled).toBe(true);
    // The reply's state shows at once, before the status it triggers comes back.
    fetchSandboxImageStatus.mockReturnValueOnce(new Promise(() => {}));
    await act(async () => answer({ ok: true, pull: { state: "cancelled" } }));
    expect(banner()?.textContent).toBe("Update cancelled. Sessions keep the current image.");
    fetchSandboxImageStatus.mockResolvedValue(status({ state: "available", pull: { state: "cancelled" } }));
    fireEvent.click(screen.getByRole("button", { name: "Update now" }));
    expect(pullSandboxImage).toHaveBeenCalledOnce();
    expect(banner()?.textContent).toBe(DOWNLOADING);
  });

  it("cancels the image on the banner, not whatever the default is by then", async () => {
    await mount({ ...running(), image: "ghcr.io/example/other:1" });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(cancelSandboxImagePull).toHaveBeenCalledWith("ghcr.io/example/other:1");
  });
});

describe("deriveBanner", () => {
  const OTHER = "ghcr.io/example/other:1";
  const attempt = (over: Partial<Attempt> = {}): Attempt => ({
    id: 1,
    image: IMAGE,
    digest: "sha256:new",
    since: 0,
    replyOut: false,
    confirmed: null,
    accepted: false,
    refused: false,
    refusal: null,
    ...over,
  });
  const input = (over: Partial<BannerInputs> = {}): BannerInputs => ({
    status: status(),
    attempt: null,
    cancel: null,
    seenRunning: null,
    hiddenImage: null,
    dismissedNotice: null,
    dismissedDigest: null,
    configUnreadable: false,
    configNoticeDismissed: false,
    ...over,
  });
  const runningPull = { state: "running" } as SandboxImagePull;
  const current = (image: string, pull: SandboxImagePull) => status({ image, state: "current", pull } as never);
  const refusedA = attempt({ refused: true, refusal: "pulls are off" });

  it("shows the first state that applies, in order", () => {
    const rows: [string, BannerInputs, string | null, boolean][] = [
      ["an unreadable config", input({ configUnreadable: true, attempt: refusedA }), "config_unreadable", false],
      ["a dismissed config notice", input({ configUnreadable: true, configNoticeDismissed: true }), null, false],
      ["no status yet", input({ status: null }), null, false],
      ["checks off", input({ status: status({ checks_enabled: false }) }), null, false],
      ["a running pull", input({ status: status({ pull: runningPull }) }), "updating", true],
      ["a hidden running pull", input({ status: status({ pull: runningPull }), hiddenImage: IMAGE }), null, true],
      [
        "a refusal doesn't outrank a running pull",
        input({ status: { ...status({ pull: runningPull }), image: OTHER }, attempt: refusedA }),
        "updating",
        true,
      ],
      ["a refusal", input({ attempt: refusedA }), "failed", false],
      ["a dismissed refusal", input({ attempt: { ...refusedA, refusal: null } }), "available", false],
      ["a pull this page saw", input({ status: current(IMAGE, { state: "done" }), seenRunning: IMAGE }), "done", false],
      [
        "the accepted attempt's pull",
        input({ status: current(IMAGE, { state: "done" }), attempt: attempt({ accepted: true }) }),
        "done",
        false,
      ],
      [
        "a refused attempt owns no outcome",
        input({ status: current(IMAGE, { state: "done" }), attempt: { ...refusedA, refusal: null } }),
        null,
        false,
      ],
      [
        "another image seen owns no outcome",
        input({ status: current(IMAGE, { state: "failed", message: "x", error: "y" } as never), seenRunning: OTHER }),
        null,
        false,
      ],
      [
        "a dismissed outcome",
        input({ status: current(IMAGE, { state: "done" }), seenRunning: IMAGE, dismissedNotice: IMAGE }),
        null,
        false,
      ],
      [
        "an image published since the pull",
        input({ status: status({ remote_digest: "sha256:newer", pull: { state: "done" } }), seenRunning: IMAGE }),
        "available",
        false,
      ],
      ["an offer", input(), "available", false],
      ["an offer the Daemon can't pull", input({ status: status({ pull_blocked: "disabled" }) }), "gated", false],
      ["a dismissed offer", input({ dismissedDigest: "sha256:new" }), null, false],
    ];
    for (const [name, given, kind, running] of rows) {
      const shown = deriveBanner(given);
      expect(shown.view?.kind ?? null, name).toBe(kind);
      expect(shown.running !== null, `${name}: running`).toBe(running);
    }
  });
});
