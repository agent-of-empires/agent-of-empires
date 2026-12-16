import { describe, expect, it } from "vitest";
import { aoeSessionIds, linkPeerAccess } from "../aoeTools";

describe("aoeSessionIds", () => {
  it("adds the created session from the result, once", () => {
    expect(
      aoeSessionIds({ parent_session_id: "76fe33cbeb82417e" }, JSON.stringify({ id: "0123456789abcdef" })),
    ).toEqual(["76fe33cbeb82417e", "0123456789abcdef"]);
    expect(aoeSessionIds({ session_id: "76fe33cbeb82417e" }, JSON.stringify({ id: "76fe33cbeb82417e" }))).toEqual([
      "76fe33cbeb82417e",
    ]);
  });
});

describe("linkPeerAccess", () => {
  const sessions = [{ id: "peer", mcp_access: "full" as const }, { id: "child" }];
  it("reads the reach of the session a link or adopt names", () => {
    expect(linkPeerAccess(sessions, { kind: "link", peer: "peer" })).toBe("full");
    expect(linkPeerAccess(sessions, { kind: "adopt", child: "child" })).toBe("inherit");
    expect(linkPeerAccess(sessions, { kind: "link", peer: "gone" })).toBeUndefined();
    expect(linkPeerAccess(sessions, { kind: "escalate" })).toBeUndefined();
  });
});
