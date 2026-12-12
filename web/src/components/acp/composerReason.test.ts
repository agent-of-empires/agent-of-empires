import { describe, expect, it } from "vitest";

import { composerReason, type ComposerReasonInput } from "./composerReason";

const ready: ComposerReasonInput = {
  agent: "Claude Code",
  blocked: null,
  readOnly: false,
  waitingFor: null,
  workerStarting: false,
  workerDown: false,
  rateLimitParked: false,
  rateLimit: null,
  rateLimitAutoResume: true,
};
const GONE = "Recreate the container to send messages.";

describe("composerReason", () => {
  it("says what Send does in each state, a blocking reason first and then the state cards' order", () => {
    const rows: Array<[string, Partial<ComposerReasonInput>, ReturnType<typeof composerReason>]> = [
      ["ready", {}, null],
      ["container gone", { blocked: GONE }, { text: GONE, blocking: true }],
      [
        "container gone outranks the rest",
        { blocked: GONE, workerDown: true, rateLimitParked: true, waitingFor: "Claude Code" },
        { text: GONE, blocking: true },
      ],
      [
        "read-only outranks every delayed send",
        { readOnly: true, workerDown: true, rateLimitParked: true },
        { text: "This Daemon is read-only, so messages can't be sent.", blocking: true },
      ],
      [
        "a gone container's own remedy outranks read-only",
        { blocked: GONE, readOnly: true },
        { text: GONE, blocking: true },
      ],
      ["new Session starting", { waitingFor: "Codex" }, { text: "Sends when Codex is ready.", blocking: false }],
      ["restarting", { workerStarting: true }, { text: "Sends when Claude Code starts.", blocking: false }],
      [
        "starting outranks stopped",
        { workerStarting: true, workerDown: true },
        { text: "Sends when Claude Code starts.", blocking: false },
      ],
      [
        "stopped",
        { workerDown: true },
        { text: "Claude Code is stopped: Send starts it, then sends.", blocking: false },
      ],
      [
        "stopped outranks the usage limit",
        { workerDown: true, rateLimitParked: true },
        { text: "Claude Code is stopped: Send starts it, then sends.", blocking: false },
      ],
      [
        "usage limit, auto-resume off",
        { rateLimitParked: true, rateLimitAutoResume: false },
        { text: "Held until you resume: auto-resume is off.", blocking: false },
      ],
      [
        "usage limit, auto-resume unknown",
        { rateLimitParked: true, rateLimitAutoResume: undefined },
        { text: "Held by the rate limit.", blocking: false },
      ],
      [
        "usage limit, no reset time",
        { rateLimitParked: true },
        { text: "Sends after the rate limit lifts.", blocking: false },
      ],
    ];
    expect(rows.map(([name, input]) => [name, composerReason({ ...ready, ...input })])).toEqual(
      rows.map(([name, , want]) => [name, want]),
    );
  });
});
