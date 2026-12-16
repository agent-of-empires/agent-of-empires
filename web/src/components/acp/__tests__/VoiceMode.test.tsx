// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PromptSendOutcome } from "../../../hooks/useAcpSession";
import type { ActivityRow } from "../../../lib/acpTypes";
import { VoiceMode } from "../VoiceMode";

const at = "2026-12-11T10:00:00Z";

function row(id: string, kind: ActivityRow["kind"], text: string): ActivityRow {
  return { id, kind, text, at };
}

type FakeRecognition = {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onresult: ((event: unknown) => void) | null;
  onerror: ((event: unknown) => void) | null;
  onend: (() => void) | null;
  start: ReturnType<typeof vi.fn>;
  stop: ReturnType<typeof vi.fn>;
  abort: ReturnType<typeof vi.fn>;
};

let recognition: FakeRecognition | null = null;
const spoken: Array<{ text: string; onend?: () => void }> = [];

/** Queue removals this panel subscribed to, so a test can report the user's remove. */
const drops = new Map<string, (promptIds: ReadonlySet<string>) => void>();

vi.mock("../../../hooks/useAcpSession", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../hooks/useAcpSession")>();
  return {
    ...actual,
    subscribeQueueDrops: (sessionId: string, listener: (promptIds: ReadonlySet<string>) => void) => {
      drops.set(sessionId, listener);
      return () => drops.delete(sessionId);
    },
  };
});

function setVisibility(state: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

/** Reports the whole utterance, as the engine does when nothing is still provisional. */
function speakResult(text: string, final: boolean) {
  speakParts([{ text, final }]);
}

function speakParts(parts: Array<{ text: string; final: boolean }>) {
  act(() => {
    recognition?.onresult?.({
      resultIndex: 0,
      results: parts.map((part) => ({ isFinal: part.final, 0: { transcript: part.text } })),
    });
  });
}

const AUTO_SEND_KEY = "aoe:voice-auto-send:v1";

/** A stand-in send path reporting the id the command's row will land under. */
const acceptsAs = (promptId: string, queued = false) => vi.fn(() => ({ kind: "accepted" as const, promptId, queued }));

function props(overrides: Partial<Parameters<typeof VoiceMode>[0]> = {}) {
  return { sessionId: "s1", activity: [] as ActivityRow[], turnActive: false, onClose: () => {}, ...overrides };
}

beforeEach(() => {
  window.localStorage.clear();
  // Manual confirmation is the opt-in path; the default sends on a pause.
  window.localStorage.setItem(AUTO_SEND_KEY, "false");
  recognition = null;
  spoken.length = 0;
  drops.clear();
  // `new` on a function that returns an object yields that object.
  (window as unknown as { SpeechRecognition?: unknown }).SpeechRecognition = function () {
    const instance: FakeRecognition = {
      continuous: false,
      interimResults: false,
      lang: "",
      onresult: null,
      onerror: null,
      onend: null,
      start: vi.fn(),
      stop: vi.fn(),
      abort: vi.fn(),
    };
    recognition = instance;
    return instance;
  };
  class FakeUtterance {
    lang = "";
    rate = 1;
    text: string;
    onend: (() => void) | null = null;
    onerror: (() => void) | null = null;
    constructor(text: string) {
      this.text = text;
    }
  }
  (window as unknown as { SpeechSynthesisUtterance?: unknown }).SpeechSynthesisUtterance = FakeUtterance;
  (window as unknown as { speechSynthesis?: unknown }).speechSynthesis = {
    speak: (utterance: FakeUtterance) => spoken.push({ text: utterance.text, onend: utterance.onend ?? undefined }),
    cancel: vi.fn(),
  };
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  setVisibility("visible");
  window.localStorage.clear();
  delete (window as unknown as { SpeechRecognition?: unknown }).SpeechRecognition;
  delete (window as unknown as { SpeechSynthesisUtterance?: unknown }).SpeechSynthesisUtterance;
  delete (window as unknown as { speechSynthesis?: unknown }).speechSynthesis;
});

describe("VoiceMode", () => {
  it("sends on its own once the speaker pauses", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    render(<VoiceMode {...props({ onSend })} />);

    expect(screen.getByText("Listening. Speak, and it sends when you pause.")).toBeTruthy();
    speakResult("run the tests", true);
    expect(onSend).not.toHaveBeenCalled();

    act(() => {
      vi.advanceTimersByTime(2000);
    });

    expect(onSend).toHaveBeenCalledWith("run the tests");
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();
  });

  it("waits for a tap when auto-send is off", () => {
    const onSend = acceptsAs("u1");
    render(<VoiceMode {...props({ onSend })} />);

    expect(screen.getByText("Listening. Say what you need.")).toBeTruthy();
    expect(recognition?.start).toHaveBeenCalled();

    speakResult("run the tests", true);

    expect(screen.getByTestId("voice-candidate").textContent).toBe("run the tests");
    expect(onSend).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(onSend).toHaveBeenCalledWith("run the tests");
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();
    expect(recognition?.stop).toHaveBeenCalled();
  });

  it("does not send a finalized prefix while an interim suffix is pending", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    render(<VoiceMode {...props({ onSend })} />);

    // The engine finalized the first half and is still revising the rest.
    speakParts([
      { text: "restart the worker", final: true },
      { text: " after the backup", final: false },
    ]);
    expect(screen.getByTestId("voice-heard").textContent).toBe("restart the worker after the backup");
    act(() => {
      vi.advanceTimersByTime(4000);
    });
    // The wait is suspended, so the shown phrase is not sent as its prefix.
    expect(onSend).not.toHaveBeenCalled();

    // Once the whole phrase is final it sends what the user saw.
    speakParts([{ text: "restart the worker after the backup", final: true }]);
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(onSend).toHaveBeenCalledWith("restart the worker after the backup");
  });

  it("offers the whole shown phrase when recognition ends before finalizing it", () => {
    const onSend = acceptsAs("u1");
    render(<VoiceMode {...props({ onSend })} />);

    speakParts([
      { text: "restart the worker", final: true },
      { text: " after the backup", final: false },
    ]);
    act(() => recognition?.onend?.());

    expect(screen.getByTestId("voice-candidate").textContent).toBe("restart the worker after the backup");
    expect(onSend).not.toHaveBeenCalled();
  });

  it("forgets a declined command instead of prefixing it to the next one", () => {
    render(<VoiceMode {...props({ onSend: vi.fn() })} />);

    speakResult("run the tests", true);
    // The engine ends the session as the command stops the microphone, after the
    // final result the discarded words are still held.
    act(() => recognition?.onend?.());
    fireEvent.click(screen.getByRole("button", { name: "Say again" }));

    speakResult("deploy", true);
    expect(screen.getByTestId("voice-candidate").textContent).toBe("deploy");
  });

  it("settles a phrase heard before the panel was covered", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    const base = props({ onSend });
    const { rerender } = render(<VoiceMode {...base} active={true} />);

    speakResult("run the tests", true);
    rerender(<VoiceMode {...base} active={false} />);
    act(() => {
      vi.advanceTimersByTime(4000);
    });
    expect(onSend).not.toHaveBeenCalled();

    rerender(<VoiceMode {...base} active={true} />);
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(onSend).toHaveBeenCalledWith("run the tests");
  });

  it("ignores a result that lands after the command was sent", async () => {
    const onSend = acceptsAs("u1");
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("open the file", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    expect(onSend).toHaveBeenCalledWith("open the file");

    // The engine finalizes the rest of the utterance after the send.
    speakResult("and run it", true);
    act(() => recognition?.onend?.());

    const after: ActivityRow[] = [row("u1", "user_prompt", "open the file"), row("a1", "message", "Opened.")];
    rerender(<VoiceMode {...props({ activity: after, onSend })} />);
    act(() => spoken[0]?.onend?.());

    speakResult("close it", true);
    expect(screen.getByTestId("voice-candidate").textContent).toBe("close it");
  });

  it("ends the loop on a turn that failed after its prompt landed", async () => {
    const onSend = acceptsAs("u1");
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);
    // Awaiting the click commits the send id before the turn state changes.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props({ activity: landing, turnActive: true, onSend })} />);
    rerender(<VoiceMode {...props({ activity: landing, sessionError: "The agent stopped.", onSend })} />);

    expect(screen.getByText("The agent stopped.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("ends the loop on a failure that appears after the cleared banner", async () => {
    const onSend = acceptsAs("u1");
    // The banner still shows the previous turn's error when the panel opens.
    const { rerender } = render(<VoiceMode {...props({ onSend, sessionError: "Rate limited." })} />);
    speakResult("run the tests", true);
    // The caller clears that banner as part of the send, so the panel lands on a clear one.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
      rerender(<VoiceMode {...props({ onSend })} />);
    });

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props({ activity: landing, turnActive: true, onSend })} />);
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();

    rerender(<VoiceMode {...props({ activity: landing, sessionError: "Rate limited.", onSend })} />);

    expect(screen.getByText("Rate limited.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
    expect(screen.queryByText("Listening. Say what you need.")).toBeNull();
  });

  it("does not settle a covering session's phrase on a hidden then shown page", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    const base = props({ onSend });
    const { rerender } = render(<VoiceMode {...base} active={true} />);

    speakResult("deploy", true);
    rerender(<VoiceMode {...base} active={false} />);
    setVisibility("hidden");
    setVisibility("visible");
    act(() => {
      vi.advanceTimersByTime(4000);
    });
    expect(onSend).not.toHaveBeenCalled();

    rerender(<VoiceMode {...base} active={true} />);
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(onSend).toHaveBeenCalledWith("deploy");
  });

  it("holds the screen wake lock only while the loop runs", async () => {
    const release = vi.fn(() => Promise.resolve());
    const request = vi.fn(() => Promise.resolve({ released: false, release, addEventListener: () => {} }));
    Object.defineProperty(navigator, "wakeLock", { configurable: true, value: { request } });

    render(<VoiceMode {...props({ onSend: vi.fn() })} />);
    await act(async () => {});
    expect(request).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "End" }));
    await act(async () => {});
    expect(release).toHaveBeenCalledTimes(1);

    delete (navigator as unknown as { wakeLock?: unknown }).wakeLock;
  });

  it("speaks only the filtered prose of the finished turn", async () => {
    const onSend = acceptsAs("u1");
    const before: ActivityRow[] = [row("u0", "user_prompt", "older turn"), row("a0", "message", "Older answer.")];
    const after: ActivityRow[] = [
      ...before,
      row("u1", "user_prompt", "run the tests"),
      row("a1", "message", "```\ncargo test\n```\nAll tests pass."),
    ];
    const starts = () => recognition?.start.mock.calls.length ?? 0;
    const { rerender } = render(<VoiceMode {...props({ activity: before, onSend })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    const startsAtSend = starts();

    rerender(<VoiceMode {...props({ activity: after, turnActive: true, onSend })} />);
    expect(spoken).toEqual([]);

    rerender(<VoiceMode {...props({ activity: after, onSend })} />);
    expect(spoken.map((s) => s.text)).toEqual(["Code omitted. All tests pass."]);
    expect(screen.getByText("Reading the answer.")).toBeTruthy();

    act(() => spoken[0]?.onend?.());
    expect(screen.getByText("Listening. Say what you need.")).toBeTruthy();
    // The loop reopens the microphone rather than only relabelling the phase.
    expect(starts()).toBeGreaterThan(startsAtSend);
  });

  it("stays silent while the page is hidden and speaks when it returns", async () => {
    const onSend = acceptsAs("u1");
    const after: ActivityRow[] = [row("u1", "user_prompt", "run the tests"), row("a1", "message", "All tests pass.")];
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    setVisibility("hidden");
    rerender(<VoiceMode {...props({ activity: after, onSend })} />);
    expect(spoken).toEqual([]);

    setVisibility("visible");
    expect(spoken.map((s) => s.text)).toEqual(["All tests pass."]);
  });

  it("goes quiet when its session view is covered", async () => {
    const onSend = acceptsAs("u1");
    const after: ActivityRow[] = [row("u1", "user_prompt", "run the tests"), row("a1", "message", "All tests pass.")];
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    rerender(<VoiceMode {...props({ activity: after, active: false, onSend })} />);
    expect(spoken).toEqual([]);
    expect(recognition?.abort).toHaveBeenCalled();

    // The held reply is read once the panel is in front again.
    rerender(<VoiceMode {...props({ activity: after, active: true, onSend })} />);
    expect(spoken.map((s) => s.text)).toEqual(["All tests pass."]);
  });

  it("waits through an earlier turn when the command is queued", async () => {
    const onSend = acceptsAs("u1", true);
    const before: ActivityRow[] = [row("u0", "user_prompt", "older turn"), row("a0", "message", "Older answer.")];
    const { rerender } = render(<VoiceMode {...props({ activity: before, turnActive: true, onSend })} />);
    speakResult("new task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    // The earlier turn ends, but the queued command has not started.
    rerender(<VoiceMode {...props({ activity: before, onSend })} />);
    expect(spoken).toEqual([]);
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();

    // The queue drains: our prompt lands, runs, and its answer is read.
    const queued: ActivityRow[] = [...before, row("u1", "user_prompt", "new task"), row("a1", "message", "Started.")];
    rerender(<VoiceMode {...props({ activity: queued, turnActive: true, onSend })} />);
    rerender(<VoiceMode {...props({ activity: queued, onSend })} />);
    expect(spoken.map((s) => s.text)).toEqual(["Started."]);
  });

  it("reads the matched prompt's turn, not a later one that lands first", async () => {
    const onSend = acceptsAs("u1", true);
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("my task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    // Another client's prompt and its reply arrive before this command's row does.
    const crowded: ActivityRow[] = [
      row("u1", "user_prompt", "my task"),
      row("a1", "message", "Mine."),
      row("u2", "user_prompt", "someone else"),
      row("a2", "message", "Theirs."),
    ];
    rerender(<VoiceMode {...props({ activity: crowded, onSend })} />);

    expect(spoken.map((s) => s.text)).toEqual(["Mine."]);
  });

  it("stops waiting when the user removes the queued command", async () => {
    const onSend = acceptsAs("u1", true);
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("new task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    rerender(<VoiceMode {...props({ onSend })} />);

    act(() => drops.get("s1")?.(new Set(["u1"])));

    expect(screen.getByText("The queued command was removed, so voice mode stopped.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("keeps waiting when a clear removes other queued commands", async () => {
    const onSend = acceptsAs("u1", true);
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("new task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    rerender(<VoiceMode {...props({ onSend })} />);

    act(() => drops.get("s1")?.(new Set(["q9"])));

    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Close" })).toBeNull();
  });

  it("stops listening and explains a blocked microphone", () => {
    render(<VoiceMode {...props({ onSend: vi.fn() })} />);
    act(() => recognition?.onerror?.({ error: "not-allowed" }));
    expect(screen.getByText(/Microphone access is blocked/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("reports a refused send instead of waiting forever", async () => {
    // A refusal submits nothing, so the outcome carries the sender's reason.
    const onSend = vi.fn(() => ({ kind: "refused" as const, message: "Could not send prompt (500)." }));
    render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    expect(screen.getByText("Could not send prompt (500).")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("reports a send that may still run as a failure and does not follow its turn", async () => {
    const message = "Could not send prompt (500). boom";
    const onSend = vi.fn(() => ({ kind: "uncertain" as const, rowId: "u1", message }));
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    expect(screen.getByText(message)).toBeTruthy();

    rerender(
      <VoiceMode {...props({ activity: [row("u1", "user_prompt", "run the tests")], turnActive: true, onSend })} />,
    );
    expect(screen.queryByText("Waiting for the agent to finish the turn.")).toBeNull();
    expect(screen.getByText(message)).toBeTruthy();
  });

  it("reports a send that resolves with no reason", async () => {
    render(<VoiceMode {...props({ onSend: () => ({ kind: "refused" as const, message: null }) })} />);
    speakResult("run the tests", true);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    expect(screen.getByText("Could not send the command. Check the session and try again.")).toBeTruthy();
  });

  it("does not send a half-heard phrase when the panel closes", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    render(<VoiceMode {...props({ onSend })} />);

    speakResult("deploy the", false);
    expect(screen.getByTestId("voice-heard").textContent).toBe("deploy the");

    fireEvent.click(screen.getByRole("button", { name: "Close voice mode" }));
    // The engine reports the end of the session that the close aborted.
    act(() => recognition?.onend?.());
    act(() => {
      vi.advanceTimersByTime(4000);
    });

    expect(onSend).not.toHaveBeenCalled();
  });

  it("does not send a half-heard phrase when the session view is covered", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    const base = props({ onSend });
    const { rerender } = render(<VoiceMode {...base} active />);

    speakResult("deploy the", false);
    rerender(<VoiceMode {...base} active={false} />);
    act(() => recognition?.onend?.());
    act(() => {
      vi.advanceTimersByTime(4000);
    });

    expect(onSend).not.toHaveBeenCalled();
  });

  it("does not send a finalized prefix after a covered panel resumes with an interim suffix", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    const base = props({ onSend });
    const { rerender } = render(<VoiceMode {...base} active />);

    speakResult("restart the worker", true);
    speakParts([
      { text: "restart the worker", final: true },
      { text: " after the backup", final: false },
    ]);
    rerender(<VoiceMode {...base} active={false} />);
    act(() => recognition?.onend?.());
    rerender(<VoiceMode {...base} active />);
    act(() => {
      vi.advanceTimersByTime(4000);
    });

    expect(onSend).not.toHaveBeenCalled();
  });

  it("keeps finalized words across a covered panel and prefixes the resumed result", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = acceptsAs("u1");
    vi.useFakeTimers();
    const base = props({ onSend });
    const { rerender } = render(<VoiceMode {...base} active />);

    speakResult("deploy the", true);
    rerender(<VoiceMode {...base} active={false} />);
    act(() => recognition?.onend?.());
    rerender(<VoiceMode {...base} active />);

    speakResult("staging branch", true);
    act(() => {
      vi.advanceTimersByTime(2000);
    });

    expect(onSend).toHaveBeenCalledWith("deploy the staging branch");
  });

  it("reads a turn that finished before the send id arrived", async () => {
    let answer: (outcome: PromptSendOutcome) => void = () => {};
    const onSend = vi.fn(
      () =>
        new Promise<PromptSendOutcome>((resolve) => {
          answer = resolve;
        }),
    );
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();

    // The turn runs and ends with no prose while the POST is still open.
    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props({ activity: landing, turnActive: true, onSend })} />);
    rerender(<VoiceMode {...props({ activity: landing, onSend })} />);

    await act(async () => {
      answer({ kind: "accepted", promptId: "u1", queued: false });
    });

    // There is no reply to read, but the loop must not wait for a turn that already ran.
    expect(screen.getByText("Listening. Say what you need.")).toBeTruthy();
  });

  it("does not read a later turn that was on screen when the row landed", async () => {
    const onSend = acceptsAs("u1");
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("my task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    // Another prompt already started its own turn before this row appeared.
    const crowded: ActivityRow[] = [
      row("u1", "user_prompt", "my task"),
      row("u2", "user_prompt", "someone else"),
      row("a2", "message", "Theirs."),
    ];
    rerender(<VoiceMode {...props({ activity: crowded, turnActive: true, onSend })} />);
    rerender(<VoiceMode {...props({ activity: crowded, onSend })} />);

    expect(spoken).toEqual([]);
    expect(screen.getByText("Listening. Say what you need.")).toBeTruthy();
  });

  it("speaks the reply even when a later turn raises the banner", async () => {
    const onSend = acceptsAs("u1");
    const { rerender } = render(<VoiceMode {...props({ onSend })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props({ activity: landing, turnActive: true, onSend })} />);
    // This turn replied, and another turn's failure raised the banner in the same pass.
    const done: ActivityRow[] = [...landing, row("a1", "message", "All green.")];
    rerender(<VoiceMode {...props({ activity: done, sessionError: "Rate limited.", onSend })} />);

    expect(spoken.map((s) => s.text)).toEqual(["All green."]);
    expect(screen.queryByText("Rate limited.")).toBeNull();
  });

  it("reports a failure whose text repeats the banner", async () => {
    const onSend = acceptsAs("u1", true);
    const { rerender } = render(<VoiceMode {...props({ onSend, sessionError: "Rate limited." })} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props({ activity: landing, turnActive: true, sessionError: "Rate limited.", onSend })} />);
    // The command failed with the same text that was already on the banner.
    rerender(<VoiceMode {...props({ activity: landing, sessionError: "Rate limited.", onSend })} />);

    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
    expect(screen.queryByText("Listening. Say what you need.")).toBeNull();
  });

  it("reports a disabled session instead of listening", () => {
    render(
      <VoiceMode
        {...props({ onSend: vi.fn(), disabledReason: "This session is offline. Reconnect before using voice." })}
      />,
    );
    expect(screen.getByText("This session is offline. Reconnect before using voice.")).toBeTruthy();
    expect(recognition).toBeNull();
  });
});
