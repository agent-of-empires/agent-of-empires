// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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

function setVisibility(state: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

function speakResult(text: string, final: boolean) {
  act(() => {
    recognition?.onresult?.({
      resultIndex: 0,
      results: [{ isFinal: final, 0: { transcript: text } }],
    });
  });
}

const AUTO_SEND_KEY = "aoe:voice-auto-send:v1";

/** A stand-in send path reporting the id the command's row will land under. */
const sendsAs = (id: string) => vi.fn(() => id);

beforeEach(() => {
  window.localStorage.clear();
  // Manual confirmation is the opt-in path; the default sends on a pause.
  window.localStorage.setItem(AUTO_SEND_KEY, "false");
  recognition = null;
  spoken.length = 0;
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
    const onSend = vi.fn();
    vi.useFakeTimers();
    render(<VoiceMode activity={[]} turnActive={false} onSend={onSend} onClose={() => {}} />);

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
    const onSend = vi.fn();
    render(<VoiceMode activity={[]} turnActive={false} onSend={onSend} onClose={() => {}} />);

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

  it("forgets a declined command instead of prefixing it to the next one", () => {
    render(<VoiceMode activity={[]} turnActive={false} onSend={vi.fn()} onClose={() => {}} />);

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
    const onSend = vi.fn();
    vi.useFakeTimers();
    const props = { activity: [] as ActivityRow[], turnActive: false, onSend, onClose: () => {} };
    const { rerender } = render(<VoiceMode {...props} active={true} />);

    speakResult("run the tests", true);
    rerender(<VoiceMode {...props} active={false} />);
    act(() => {
      vi.advanceTimersByTime(4000);
    });
    expect(onSend).not.toHaveBeenCalled();

    rerender(<VoiceMode {...props} active={true} />);
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(onSend).toHaveBeenCalledWith("run the tests");
  });

  it("ignores a result that lands after the command was sent", async () => {
    const onSend = sendsAs("u1");
    const { rerender } = render(<VoiceMode activity={[]} turnActive={false} onSend={onSend} onClose={() => {}} />);
    speakResult("open the file", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    expect(onSend).toHaveBeenCalledWith("open the file");

    // The engine finalizes the rest of the utterance after the send.
    speakResult("and run it", true);
    act(() => recognition?.onend?.());

    const after: ActivityRow[] = [row("u1", "user_prompt", "open the file"), row("a1", "message", "Opened.")];
    rerender(<VoiceMode activity={after} turnActive={false} onSend={onSend} onClose={() => {}} />);
    act(() => spoken[0]?.onend?.());

    speakResult("close it", true);
    expect(screen.getByTestId("voice-candidate").textContent).toBe("close it");
  });

  it("ends the loop on a turn that failed after its prompt landed", () => {
    const props = { activity: [] as ActivityRow[], turnActive: false, onSend: sendsAs("u1"), onClose: () => {} };
    const { rerender } = render(<VoiceMode {...props} />);
    speakResult("run the tests", true);
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props} activity={landing} turnActive />);
    rerender(<VoiceMode {...props} activity={landing} sessionError="The agent stopped with an error." />);

    expect(screen.getByText("The agent stopped with an error.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("ends the loop on a failure that repeats the banner the send cleared", () => {
    const props = { activity: [] as ActivityRow[], turnActive: false, onSend: sendsAs("u1"), onClose: () => {} };
    // The banner still shows the previous turn's error when the panel opens.
    const { rerender } = render(<VoiceMode {...props} sessionError="Rate limited." />);
    speakResult("run the tests", true);
    // The caller clears that banner on send, so the same words coming back are new.
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    rerender(<VoiceMode {...props} sessionError={null} />);

    const landing: ActivityRow[] = [row("u1", "user_prompt", "run the tests")];
    rerender(<VoiceMode {...props} activity={landing} turnActive sessionError={null} />);
    rerender(<VoiceMode {...props} activity={landing} sessionError="Rate limited." />);

    expect(screen.getByText("Rate limited.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
    expect(screen.queryByText("Listening. Say what you need.")).toBeNull();
  });

  it("does not settle a covering session's phrase on a hidden then shown page", () => {
    window.localStorage.setItem(AUTO_SEND_KEY, "true");
    const onSend = vi.fn();
    vi.useFakeTimers();
    const props = { activity: [] as ActivityRow[], turnActive: false, onSend, onClose: () => {} };
    const { rerender } = render(<VoiceMode {...props} active={true} />);

    speakResult("deploy", true);
    rerender(<VoiceMode {...props} active={false} />);
    setVisibility("hidden");
    setVisibility("visible");
    act(() => {
      vi.advanceTimersByTime(4000);
    });
    expect(onSend).not.toHaveBeenCalled();

    rerender(<VoiceMode {...props} active={true} />);
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(onSend).toHaveBeenCalledWith("deploy");
  });

  it("holds the screen wake lock only while the loop runs", async () => {
    const release = vi.fn(() => Promise.resolve());
    const request = vi.fn(() => Promise.resolve({ released: false, release, addEventListener: () => {} }));
    Object.defineProperty(navigator, "wakeLock", { configurable: true, value: { request } });

    render(<VoiceMode activity={[]} turnActive={false} onSend={vi.fn()} onClose={() => {}} />);
    await act(async () => {});
    expect(request).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "End" }));
    await act(async () => {});
    expect(release).toHaveBeenCalledTimes(1);

    delete (navigator as unknown as { wakeLock?: unknown }).wakeLock;
  });

  it("speaks only the filtered prose of the finished turn", async () => {
    const send = sendsAs("u1");
    const before: ActivityRow[] = [row("u0", "user_prompt", "older turn"), row("a0", "message", "Older answer.")];
    const after: ActivityRow[] = [
      ...before,
      row("u1", "user_prompt", "run the tests"),
      row("a1", "message", "```\ncargo test\n```\nAll tests pass."),
    ];
    const starts = () => recognition?.start.mock.calls.length ?? 0;
    const { rerender } = render(<VoiceMode activity={before} turnActive={false} onSend={send} onClose={() => {}} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    const startsAtSend = starts();

    rerender(<VoiceMode activity={after} turnActive onSend={send} onClose={() => {}} />);
    expect(spoken).toEqual([]);

    rerender(<VoiceMode activity={after} turnActive={false} onSend={send} onClose={() => {}} />);
    expect(spoken.map((s) => s.text)).toEqual(["Code omitted. All tests pass."]);
    expect(screen.getByText("Reading the answer.")).toBeTruthy();

    act(() => spoken[0]?.onend?.());
    expect(screen.getByText("Listening. Say what you need.")).toBeTruthy();
    // The loop reopens the microphone rather than only relabelling the phase.
    expect(starts()).toBeGreaterThan(startsAtSend);
  });

  it("stays silent while the page is hidden and speaks when it returns", async () => {
    const before: ActivityRow[] = [];
    const send = sendsAs("u1");
    const after: ActivityRow[] = [row("u1", "user_prompt", "run the tests"), row("a1", "message", "All tests pass.")];
    const { rerender } = render(<VoiceMode activity={before} turnActive={false} onSend={send} onClose={() => {}} />);
    speakResult("run the tests", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    setVisibility("hidden");
    rerender(<VoiceMode activity={after} turnActive={false} onSend={send} onClose={() => {}} />);
    expect(spoken).toEqual([]);

    setVisibility("visible");
    expect(spoken.map((s) => s.text)).toEqual(["All tests pass."]);
  });

  it("goes quiet when its session view is covered", () => {
    const send = sendsAs("u1");
    const after: ActivityRow[] = [row("u1", "user_prompt", "run the tests"), row("a1", "message", "All tests pass.")];
    const { rerender } = render(<VoiceMode activity={[]} turnActive={false} onSend={send} onClose={() => {}} />);
    speakResult("run the tests", true);
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    rerender(<VoiceMode activity={after} turnActive={false} active={false} onSend={send} onClose={() => {}} />);
    expect(spoken).toEqual([]);
    expect(recognition?.abort).toHaveBeenCalled();
  });

  it("waits through an earlier turn when the command is queued", async () => {
    const send = sendsAs("u1");
    const before: ActivityRow[] = [row("u0", "user_prompt", "older turn"), row("a0", "message", "Older answer.")];
    const { rerender } = render(<VoiceMode activity={before} turnActive onSend={send} onClose={() => {}} />);
    speakResult("new task", true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });

    // The earlier turn ends, but the queued command has not started.
    rerender(<VoiceMode activity={before} turnActive={false} onSend={send} onClose={() => {}} />);
    expect(spoken).toEqual([]);
    expect(screen.getByText("Waiting for the agent to finish the turn.")).toBeTruthy();

    // The queue drains: our prompt lands, runs, and its answer is read.
    const queued: ActivityRow[] = [...before, row("u1", "user_prompt", "new task"), row("a1", "message", "Started.")];
    rerender(<VoiceMode activity={queued} turnActive onSend={send} onClose={() => {}} />);
    rerender(<VoiceMode activity={queued} turnActive={false} onSend={send} onClose={() => {}} />);
    expect(spoken.map((s) => s.text)).toEqual(["Started."]);
  });

  it("stops listening and explains a blocked microphone", () => {
    render(<VoiceMode activity={[]} turnActive={false} onSend={vi.fn()} onClose={() => {}} />);
    act(() => recognition?.onerror?.({ error: "not-allowed" }));
    expect(screen.getByText(/Microphone access is blocked/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("reports a refused send instead of waiting forever", () => {
    // A refusal submits nothing, so the send reports no id and the banner carries the reason.
    const { rerender } = render(
      <VoiceMode activity={[]} turnActive={false} onSend={vi.fn(() => null)} onClose={() => {}} />,
    );
    speakResult("run the tests", true);
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    rerender(
      <VoiceMode
        activity={[]}
        turnActive={false}
        sessionError="Could not send prompt (500)."
        onSend={vi.fn()}
        onClose={() => {}}
      />,
    );
    expect(screen.getByText("Could not send prompt (500).")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("reports a disabled session instead of listening", () => {
    render(
      <VoiceMode
        activity={[]}
        turnActive={false}
        disabledReason="This session is offline. Reconnect before using voice."
        onSend={vi.fn()}
        onClose={() => {}}
      />,
    );
    expect(screen.getByText("This session is offline. Reconnect before using voice.")).toBeTruthy();
    expect(recognition).toBeNull();
  });
});
