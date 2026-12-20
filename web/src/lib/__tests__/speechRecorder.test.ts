import { afterEach, expect, it, vi } from "vitest";
import { settledLength, startRecorder } from "../speechRecorder";

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("gives up on a sound input that never starts, and closes the microphone", async () => {
  vi.useFakeTimers();
  const track = { stop: vi.fn() };
  const close = vi.fn(async () => {});
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => ({ getTracks: () => [track] }) } });
  vi.stubGlobal(
    "AudioContext",
    class {
      audioWorklet = { addModule: async () => {} };
      resume = () => new Promise(() => {});
      close = close;
    },
  );
  const started = expect(
    startRecorder(
      { hints: [], live: () => false, signal: new AbortController().signal },
      { onDraft: () => {}, onEnded: () => {} },
    ),
  ).rejects.toThrow("The sound did not start.");
  await vi.advanceTimersByTimeAsync(3000);
  await started;
  expect(track.stop).toHaveBeenCalledOnce();
  expect(close).toHaveBeenCalledOnce();
});

it("closes the microphone at once when cancelled while it opens", async () => {
  const track = { stop: vi.fn() };
  const close = vi.fn(async () => {});
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => ({ getTracks: () => [track] }) } });
  const loading = Promise.withResolvers<void>();
  const addModule = vi.fn(() => loading.promise);
  vi.stubGlobal(
    "AudioContext",
    class {
      audioWorklet = { addModule };
      resume = async () => {};
      close = close;
    },
  );
  const abort = new AbortController();
  const started = startRecorder(
    { hints: [], live: () => false, signal: abort.signal },
    { onDraft: () => {}, onEnded: () => {} },
  );
  await vi.waitFor(() => expect(addModule).toHaveBeenCalled());
  abort.abort();
  expect(track.stop).toHaveBeenCalledOnce();
  expect(close).toHaveBeenCalledOnce();
  loading.resolve();
  await expect(started).rejects.toThrow();
  expect(close).toHaveBeenCalledOnce();
});

it.each([
  ["Please", "Please re", "Please"],
  ["please rebase the work", "Please rebase the worktree on", "Please rebase the"],
  ["", "Please", ""],
  ["run clippy", "Run Clippy, then", "Run Clippy,"],
])("after %j, %j holds up to %j", (before, now, settled) => {
  expect(now.slice(0, settledLength(before, now))).toBe(settled);
});
