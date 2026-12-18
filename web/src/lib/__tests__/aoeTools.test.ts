import { describe, expect, it } from "vitest";
import { linkPeerAccess } from "../aoeTools";

describe("linkPeerAccess", () => {
  const sessions = [{ id: "peer", mcp_access: "full" as const }, { id: "child" }];
  it("reads the reach of the session a link or adopt names", () => {
    expect(linkPeerAccess(sessions, { kind: "link", peer: "peer" })).toBe("full");
    expect(linkPeerAccess(sessions, { kind: "adopt", child: "child" })).toBe("inherit");
    expect(linkPeerAccess(sessions, { kind: "link", peer: "gone" })).toBeUndefined();
    expect(linkPeerAccess(sessions, { kind: "escalate" })).toBeUndefined();
  });
});
