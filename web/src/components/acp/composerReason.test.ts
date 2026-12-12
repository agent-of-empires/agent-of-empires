import { describe, expect, it } from "vitest";

import { composerReason, type ComposerReasonInput } from "./composerReason";

const ready: ComposerReasonInput = {
  agent: "Claude Code",
  blocked: null,
  readOnly: false,
  serverDown: false,
  waitingFor: null,
  workerStarting: false,
  workerDown: false,
};
const GONE = "Recreate the container to send messages.";
const READ_ONLY = "This Daemon is read-only, so messages can't be sent.";
const STOPPED = "Claude Code is stopped: Send starts it, then sends.";

describe("composerReason", () => {
  it("says what Send does in each state, a blocking reason first, then the state cards' order, and nothing delayed while the Daemon is unreachable", () => {
    const rows: Array<[string, Partial<ComposerReasonInput>, ReturnType<typeof composerReason>]> = [
      ["ready", {}, null],
      ["container gone", { blocked: GONE }, { text: GONE, blocking: true }],
      [
        "container gone outranks the rest",
        { blocked: GONE, readOnly: true, workerDown: true, waitingFor: "Claude Code" },
        { text: GONE, blocking: true },
      ],
      [
        "read-only outranks every delayed send",
        { readOnly: true, workerDown: true, workerStarting: true },
        { text: READ_ONLY, blocking: true },
      ],
      ["new Session starting", { waitingFor: "Codex" }, { text: "Sends when Codex is ready.", blocking: false }],
      ["restarting", { workerStarting: true }, { text: "Sends when Claude Code starts.", blocking: false }],
      [
        "starting outranks stopped",
        { workerStarting: true, workerDown: true },
        { text: "Sends when Claude Code starts.", blocking: false },
      ],
      ["stopped", { workerDown: true }, { text: STOPPED, blocking: false }],
      [
        "Daemon unreachable: no delayed send is promised",
        { serverDown: true, workerDown: true, waitingFor: "Codex" },
        null,
      ],
      [
        "Daemon unreachable: read-only still shows",
        { serverDown: true, readOnly: true },
        { text: READ_ONLY, blocking: true },
      ],
      [
        "Daemon unreachable: a gone container still shows",
        { serverDown: true, blocked: GONE },
        { text: GONE, blocking: true },
      ],
    ];
    expect(rows.map(([name, input]) => [name, composerReason({ ...ready, ...input })])).toEqual(
      rows.map(([name, , want]) => [name, want]),
    );
  });
});
