// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";

import { SessionActionProvider } from "../SessionActionProvider";
import { useSessionActions, type SessionActionsOwner } from "../usePendingSetting";
import { makeSession } from "../../__tests__/fixtures";

describe("SessionActionProvider", () => {
  it("keeps the owner identity when the polled sessions and observations change", () => {
    const seen: SessionActionsOwner[] = [];
    function Probe() {
      seen.push(useSessionActions());
      return null;
    }
    const tree = (sessions: ReturnType<typeof makeSession>[], revision: bigint) => (
      <SessionActionProvider
        sessions={sessions}
        runtimeEpoch="boot"
        observedById={{ s1: { epoch: "boot", revision } }}
        onSessionMutation={() => {}}
      >
        <Probe />
      </SessionActionProvider>
    );
    const { rerender } = render(tree([makeSession({ id: "s1" })], 1n));
    rerender(tree([makeSession({ id: "s1", title: "renamed" })], 2n));
    expect(seen.length).toBeGreaterThan(1);
    expect(new Set(seen).size).toBe(1);
  });
});
