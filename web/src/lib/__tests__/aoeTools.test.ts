import { describe, expect, it } from "vitest";
import { aoeSessionIds, linkPeerAccess } from "../aoeTools";

describe("aoeSessionIds", () => {
  it("reads the named session from the arguments", () => {
    expect(aoeSessionIds({ session_id: "76fe33cbeb82417e", message: "hi" }, undefined)).toEqual(["76fe33cbeb82417e"]);
  });

  it("adds the created session from the result, once", () => {
    expect(
      aoeSessionIds({ parent_session_id: "76fe33cbeb82417e" }, JSON.stringify({ id: "0123456789abcdef" })),
    ).toEqual(["76fe33cbeb82417e", "0123456789abcdef"]);
    expect(aoeSessionIds({ session_id: "76fe33cbeb82417e" }, JSON.stringify({ id: "76fe33cbeb82417e" }))).toEqual([
      "76fe33cbeb82417e",
    ]);
  });

  it("reads the session a create_session result nests", () => {
    expect(
      aoeSessionIds({ path: "/repo" }, JSON.stringify({ session: { id: "0123456789abcdef" }, fresh: true })),
    ).toEqual(["0123456789abcdef"]);
  });

  it("reads the parent a send_to_parent result names", () => {
    expect(
      aoeSessionIds(
        { message: "done" },
        JSON.stringify({ disposition: "sent", parent_session_id: "76fe33cbeb82417e" }),
      ),
    ).toEqual(["76fe33cbeb82417e"]);
  });

  it("collects listed sessions and caps the links", () => {
    const sessions = Array.from({ length: 9 }, (_, i) => ({ id: `${i}`.repeat(8) }));
    expect(aoeSessionIds(null, JSON.stringify({ sessions }))).toHaveLength(6);
  });

  it("ignores values that are not session ids and text that is not JSON", () => {
    expect(aoeSessionIds({ session_id: "not an id" }, "plain text")).toEqual([]);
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
