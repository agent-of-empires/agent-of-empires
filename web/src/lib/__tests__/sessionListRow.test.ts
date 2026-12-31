import { describe, expect, it } from "vitest";

import { STATUS_WORD, statusLineText, statusWordClass } from "../session";
import type { SessionStatus } from "../types";

describe("status word", () => {
  it.each<[SessionStatus, string, string]>([
    ["Running", "Running", "text-status-running"],
    ["Waiting", "Needs you", "text-status-waiting"],
    ["Idle", "Idle", "text-text-secondary"],
    ["Error", "Error", "text-status-error"],
    ["Starting", "Starting", "text-status-starting"],
    ["Stopped", "Stopped", "text-status-stopped"],
    ["Unknown", "Unknown", "text-text-secondary"],
    ["Deleting", "Deleting", "text-status-error"],
    ["Creating", "Creating", "text-status-starting"],
  ])("%s reads %s", (status, word, tone) => {
    expect(STATUS_WORD[status]).toBe(word);
    expect(statusWordClass(status)).toBe(tone);
  });
});

describe("phone status line", () => {
  it("joins the word and the branch", () => {
    expect(statusLineText("Running", "aoe-ui-worker")).toBe("Running · aoe-ui-worker");
  });

  it("shows only the word without a branch", () => {
    expect(statusLineText("Waiting", null)).toBe("Needs you");
  });

  it("puts unused days before the branch", () => {
    expect(statusLineText("Idle", "main", 12)).toBe("Idle · unused for 12 days · main");
  });
});
