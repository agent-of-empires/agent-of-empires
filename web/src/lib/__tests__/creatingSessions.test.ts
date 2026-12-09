import { describe, expect, it, vi } from "vitest";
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

  it("opens without the row once a stalled list read passes the deadline", async () => {
    const inject = vi.fn();
    const open = vi.fn();
    await openOnceListed(
      "new",
      {
        readList: (signal) =>
          new Promise((resolve) => signal.addEventListener("abort", () => resolve(null), { once: true })),
        inject,
        open,
      },
      10,
    );
    expect(inject).not.toHaveBeenCalled();
    expect(open).toHaveBeenCalledOnce();
  });

  it("still opens when the list read fails or lacks the row", async () => {
    for (const list of [null, { sessions: [makeSession({ id: "kept" })] }]) {
      const inject = vi.fn();
      const open = vi.fn();
      await openOnceListed("new", { readList: () => Promise.resolve(list), inject, open });
      expect(inject).not.toHaveBeenCalled();
      expect(open).toHaveBeenCalledOnce();
    }
  });
});
