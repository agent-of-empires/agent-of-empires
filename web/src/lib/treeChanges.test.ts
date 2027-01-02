import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { WRITE_RECEIPT_DEADLINE_MS } from "./api";
import { changedAt, oneAtATime, overlapping } from "./treeChanges";

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

const never = () => new Promise<never>(() => {});

it("sends a tree change once the one before settled, or once it is overdue, and still applies a late answer", async () => {
  const first = Promise.withResolvers<string>();
  const applied: string[] = [];
  const second = vi.fn(async () => "second");
  const landed = oneAtATime(
    "s1",
    ["x"],
    () => first.promise,
    (answer) => void applied.push(answer),
  );
  const next = oneAtATime("s1", ["y"], second, (answer) => void applied.push(answer));
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 1);
  expect(second).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  await next;
  first.resolve("first");
  await landed;
  expect(applied).toEqual(["second", "first"]);

  // An answered change lets the next go at once.
  await oneAtATime(
    "s1",
    ["x"],
    async () => "quick",
    () => {},
  );
  const third = vi.fn(async () => "third");
  await oneAtATime("s1", ["x"], third, () => {});
  expect(third).toHaveBeenCalled();
});

it("counts a queued change overdue from when it was sent", async () => {
  const third = vi.fn(async () => "third");
  void oneAtATime("s2", ["a"], never, () => {});
  void oneAtATime("s2", ["b"], never, () => {});
  const last = oneAtATime("s2", ["c"], third, () => {});
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  expect(third).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS);
  await last;
  expect(third).toHaveBeenCalled();
});

it("names a change still queued or running that a new one would overlap, until it settles", async () => {
  const held = Promise.withResolvers<void>();
  const done = oneAtATime(
    "s3",
    ["a", "src/main.rs"],
    () => held.promise,
    () => {},
  );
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

it("says a change is overdue only while the Daemon has not answered it, and records when it did", async () => {
  const late = vi.fn();
  const slowApply = vi.fn();
  vi.setSystemTime(1000);
  await oneAtATime(
    "s4",
    ["q"],
    async () => "quick",
    () => {},
    late,
  );
  // Answered, it waits on a save the person pressed meanwhile: that is no overdue answer.
  void oneAtATime("s4", ["w"], async () => "answered", never, slowApply);
  void oneAtATime("s4", ["a"], never, () => {}, late);
  await vi.advanceTimersByTimeAsync(2 * WRITE_RECEIPT_DEADLINE_MS);
  expect(slowApply).not.toHaveBeenCalled();
  expect(late).toHaveBeenCalledTimes(1);
  expect(changedAt("s4", "q")).toEqual([1000]);
  expect(changedAt("s4", "w/x")).toHaveLength(1);
  expect(changedAt("s4", "a")).toEqual([]);
});
