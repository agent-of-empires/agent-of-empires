import { describe, expect, it } from "vitest";

import { sessionState, type SessionState, type SessionStateInput } from "./sessionState";

const ready: SessionStateInput = {
  agent: "Claude Code",
  incompatible: null,
  containerGone: null,
  readOnly: false,
  conversationUnresolved: false,
  serverDown: false,
  offline: false,
  waitingFor: null,
  workerStarting: false,
  workerDown: false,
  hostRefused: false,
  stopped: false,
};
const ADAPTER = "Update the agent plugin or aoe to send.";
const GONE = "Recreate the container to send messages.";
const READ_ONLY = "This Daemon is read-only, so messages can't be sent.";
const STOPPED = "Claude Code is stopped: Send starts it, then sends.";
const DAEMON_DOWN =
  "Can't reach the Daemon right now. If a message doesn't go through, it will be marked in the transcript.";
const blocking = (text: string) => ({ text, blocking: true });
const delayed = (text: string) => ({ text, blocking: false });

describe("sessionState", () => {
  it("blocks Send rather than promising to wake a stopped worker with an unresolved conversation", () => {
    expect(sessionState({ ...ready, conversationUnresolved: true, stopped: true, workerDown: true })).toMatchObject({
      card: null,
      reason: blocking("Messages can't be sent until the conversation is ready."),
    });
  });

  it("picks one card and the line under the composer from one precedence, so they never disagree", () => {
    const rows: Array<[string, Partial<SessionStateInput>, Pick<SessionState, "card" | "reason">]> = [
      ["ready", {}, { card: null, reason: null }],
      ["adapter refused", { incompatible: ADAPTER }, { card: "adapter", reason: blocking(ADAPTER) }],
      [
        "adapter out of date outranks everything",
        {
          incompatible: ADAPTER,
          containerGone: GONE,
          readOnly: true,
          serverDown: true,
          stopped: true,
          workerDown: true,
        },
        { card: "adapter", reason: blocking(ADAPTER) },
      ],
      ["container gone", { containerGone: GONE }, { card: "container-gone", reason: blocking(GONE) }],
      [
        "container gone outranks the rest",
        { containerGone: GONE, readOnly: true, workerDown: true, stopped: true, waitingFor: "Claude Code" },
        { card: "container-gone", reason: blocking(GONE) },
      ],
      [
        "read-only outranks every delayed send, and a stopped Session still shows its card",
        { readOnly: true, workerDown: true, stopped: true },
        { card: "stopped", reason: blocking(READ_ONLY) },
      ],
      ["new Session starting", { waitingFor: "Codex" }, { card: null, reason: delayed("Sends when Codex is ready.") }],
      ["restarting", { workerStarting: true }, { card: null, reason: delayed("Sends when Claude Code starts.") }],
      [
        "an image build offers no recovery",
        { building: true, containerGone: GONE, stopped: true, workerDown: true },
        { card: null, reason: delayed("Sends when Claude Code starts.") },
      ],
      [
        "a start under way shows no card, and its line outranks stopped",
        { workerStarting: true, workerDown: true, stopped: true },
        { card: null, reason: delayed("Sends when Claude Code starts.") },
      ],
      [
        "a new Session starting shows no card either",
        { waitingFor: "Codex", stopped: true },
        { card: null, reason: delayed("Sends when Codex is ready.") },
      ],
      ["stopped", { workerDown: true, stopped: true }, { card: "stopped", reason: delayed(STOPPED) }],
      [
        "down with another banner to explain it (trash, archive, snooze, stopping): no card",
        { workerDown: true },
        { card: null, reason: delayed(STOPPED) },
      ],
      [
        "stopped while the Daemon is unreachable: the card, and the line says a failed message is marked",
        { serverDown: true, workerDown: true, stopped: true },
        { card: "stopped", reason: delayed(DAEMON_DOWN) },
      ],
      [
        "Daemon unreachable while a start is under way: its line outranks Starting",
        { serverDown: true, workerStarting: true },
        { card: null, reason: delayed(DAEMON_DOWN) },
      ],
      [
        "Daemon unreachable: read-only still shows",
        { serverDown: true, readOnly: true },
        { card: null, reason: blocking(READ_ONLY) },
      ],
      [
        "Daemon unreachable: a gone container still shows",
        { serverDown: true, containerGone: GONE },
        { card: "container-gone", reason: blocking(GONE) },
      ],
    ];
    expect(rows.map(([name, input]) => [name, sessionState({ ...ready, ...input })])).toMatchObject(
      rows.map(([name, , want]) => [name, want]),
    );
  });

  // Each row names the cards that apply at once; the expected column is the one a reorder of the cards changes.
  it("shows the lost-connection card in its place among the others", () => {
    const states: Record<string, Partial<SessionStateInput>> = {
      adapter: { incompatible: ADAPTER },
      "container-gone": { containerGone: GONE },
      starting: { workerStarting: true },
      stopped: { workerDown: true, stopped: true },
    };
    const rows: Array<[string[], SessionState["card"]]> = [
      [[], "offline"],
      [["adapter"], "adapter"],
      [["container-gone"], "container-gone"],
      [["stopped"], "offline"],
      [["starting"], "offline"],
      [["starting", "stopped"], "offline"],
    ];
    const stateOf = (names: string[]) =>
      sessionState({ ...ready, offline: true, ...Object.assign({}, ...names.map((n) => states[n])) });
    expect(rows.map(([names]) => [names.join("+"), stateOf(names).card])).toEqual(
      rows.map(([names, want]) => [names.join("+"), want]),
    );
    // Lost connection adds no line of its own: a send still goes over HTTP.
    expect(sessionState({ ...ready, offline: true }).reason).toBeNull();
    // Under a card that outranks it, Reconnect moves to the strip, which no other card needs.
    expect(rows.map(([names]) => [names.join("+"), stateOf(names).reconnectInStrip])).toEqual(
      rows.map(([names, want]) => [names.join("+"), want !== "offline"]),
    );
    expect(sessionState({ ...ready, stopped: true, workerDown: true }).reconnectInStrip).toBe(false);
  });
});
