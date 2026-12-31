import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { WRITE_RECEIPT_DEADLINE_MS } from "./api";
import { oneAtATime } from "./treeChanges";

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it("sends a tree change once the one before settled, or once it is overdue, and still lands a late answer", async () => {
  const first = Promise.withResolvers<string>();
  const second = vi.fn(async () => "second");
  const landed = oneAtATime("s1", () => first.promise);
  const next = oneAtATime("s1", second);
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 1);
  expect(second).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(await next).toBe("second");
  first.resolve("first");
  expect(await landed).toBe("first");

  // An answered change lets the next go at once.
  const third = vi.fn(async () => "third");
  await oneAtATime("s1", async () => "quick");
  expect(await oneAtATime("s1", third)).toBe("third");
});

it("counts a queued change overdue from when it was sent", async () => {
  const third = vi.fn(async () => "third");
  oneAtATime("s2", () => new Promise(() => {}));
  oneAtATime("s2", () => new Promise(() => {}));
  const last = oneAtATime("s2", third);
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(third).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(await last).toBe("third");
});
