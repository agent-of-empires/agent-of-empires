// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { STOPPED_COPY } from "../sessionState";
import { useRespawnSession } from "../../../hooks/useRespawnSession";
import { OfflineCard, StartFailedLine, StoppedCard } from "../StateCard";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const card = () => screen.getByTestId("state-card");

/** The card with its Start request held outside it, as StructuredView holds it. */
function Stopped({
  sessionId = "s1",
  ...props
}: Omit<React.ComponentProps<typeof StoppedCard>, "start"> & { sessionId?: string }) {
  const start = useRespawnSession(sessionId);
  return (
    <>
      {start.state === "failed" && start.error && <StartFailedLine error={start.error} />}
      <StoppedCard start={start} {...props} />
    </>
  );
}

describe("StoppedCard", () => {
  it.each([
    ["offers a send and Start where the server allows a restart", true, true, STOPPED_COPY.sendOrStart],
    [
      "offers a send but not Start on a writable CityHall, which takes prompts but refuses a restart",
      false,
      true,
      STOPPED_COPY.send,
    ],
    ["offers Start but not a send while the Daemon refuses prompts", true, false, STOPPED_COPY.start],
    ["offers neither on a read-only Daemon, which refuses both", false, false, null],
  ])("%s", (_label, canRestart, canSend, sentence) => {
    render(<Stopped agent="Claude Code" restartFailure={null} canRestart={canRestart} canSend={canSend} />);
    expect(card().dataset.state).toBe("stopped");
    expect(screen.getByRole("region", { name: "Claude Code is stopped" })).toBe(card());
    const sentences = [STOPPED_COPY.sendOrStart, STOPPED_COPY.send, STOPPED_COPY.start];
    expect([
      sentences.find((s) => card().textContent?.includes(s)) ?? null,
      screen.queryByRole("button", { name: "Start" }) !== null,
    ]).toEqual([sentence, canRestart]);
  });

  it("starts the Worker as the stopped banner's Reconnect did, and says the start was asked for", async () => {
    const fetchSpy = vi.fn(() => Promise.resolve({ ok: true, status: 200, text: () => Promise.resolve("") }));
    vi.stubGlobal("fetch", fetchSpy);
    render(<Stopped sessionId="s 1" agent="Codex" restartFailure={null} canRestart canSend />);
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    await waitFor(() => screen.getByText("Start requested. Messages send once Codex is ready."));
    expect(fetchSpy.mock.calls.map(([url, init]) => [url, (init as RequestInit | undefined)?.method])).toEqual([
      ["/api/sessions/s%201/acp/spawn", "POST"],
    ]);
  });

  it("names a refused start", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(() => Promise.resolve({ ok: false, status: 500, text: () => Promise.resolve("spawn failed: boom") })),
    );
    render(<Stopped agent="Codex" restartFailure={null} canRestart canSend />);
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    await waitFor(() => expect(screen.getByTestId("start-failed").textContent).toContain("Start failed:"));
    expect(screen.getByTestId("start-failed").textContent).toContain("spawn failed: boom");
  });
});

describe("OfflineCard", () => {
  it.each([
    [true, "Connection lost"],
    [false, "Couldn't connect"],
  ])("after connecting before (%s) is titled %s, and Reconnect redials", (hasEverOpened, title) => {
    const reconnect = vi.fn();
    render(<OfflineCard hasEverOpened={hasEverOpened} reconnect={reconnect} />);
    expect(card().dataset.state).toBe("offline");
    expect(screen.getByRole("heading", { name: title })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Reconnect" }));
    expect(reconnect).toHaveBeenCalledTimes(1);
  });
});
