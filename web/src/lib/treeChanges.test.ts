import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { WRITE_RECEIPT_DEADLINE_MS } from "./api";
import { oneAtATime, overlapping } from "./treeChanges";

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it("sends a tree change once the one before settled, or once it is overdue, and still lands a late answer", async () => {
  const first = Promise.withResolvers<string>();
  const second = vi.fn(async () => "second");
  const landed = oneAtATime("s1", ["x"], () => first.promise);
  const next = oneAtATime("s1", ["x"], second);
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 1);
  expect(second).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(await next).toBe("second");
  first.resolve("first");
  expect(await landed).toBe("first");

  // An answered change lets the next go at once.
  const third = vi.fn(async () => "third");
  await oneAtATime("s1", ["x"], async () => "quick");
  expect(await oneAtATime("s1", ["x"], third)).toBe("third");
});

it("counts a queued change overdue from when it was sent", async () => {
  const third = vi.fn(async () => "third");
  oneAtATime("s2", ["x"], () => new Promise(() => {}));
  oneAtATime("s2", ["x"], () => new Promise(() => {}));
  const last = oneAtATime("s2", ["x"], third);
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(third).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(await last).toBe("third");
});

it("names a change still queued or running that a new one would overlap, until it settles", async () => {
  const held = Promise.withResolvers<void>();
  const done = oneAtATime("s3", ["a", "src/main.rs"], () => held.promise);
  expect(overlapping("s3", ["a"])).toBe("a");
  expect(overlapping("s3", ["a/x"])).toBe("a");
  // A folder holding a path of the running change overlaps it too.
  expect(overlapping("s3", ["src"])).toBe("src/main.rs");
  expect(overlapping("s3", ["b"])).toBeNull();
  held.resolve();
  await done;
  await vi.advanceTimersByTimeAsync(0);
  expect(overlapping("s3", ["a"])).toBeNull();
});

it("says once that a change is overdue, and never for one answered in time", async () => {
  const late = vi.fn();
  const quick = vi.fn();
  await oneAtATime("s4", ["q"], async () => "quick", quick);
  oneAtATime("s4", ["a"], () => new Promise(() => {}), late);
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 1);
  expect(late).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(late).toHaveBeenCalledTimes(1);
  expect(quick).not.toHaveBeenCalled();
});
