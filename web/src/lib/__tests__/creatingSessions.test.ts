import { describe, expect, it } from "vitest";
import { makeSession } from "../../components/__tests__/fixtures";
import { openOnceListed } from "../creatingSessions";

describe("openOnceListed", () => {
  it("opens a handed-off Session only after a delayed list read put its row in the list", async () => {
    const order: string[] = [];
    let answer!: (list: { sessions: ReturnType<typeof makeSession>[] }) => void;
    const opening = openOnceListed("new", {
      readList: () => new Promise((resolve) => (answer = resolve)),
      inject: (session) => order.push(`inject ${session.id}`),
      open: () => order.push("open"),
    });
    await Promise.resolve();
    expect(order).toEqual([]);

    answer({ sessions: [makeSession({ id: "kept" }), makeSession({ id: "new", status: "Creating" })] });
    await opening;
    expect(order).toEqual(["inject new", "open"]);
  });
});
