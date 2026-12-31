import { onTestFinished, vi } from "vitest";

import { ANSWER_DELAY_MS } from "../../dialogHooks";

/** Moves the clock past the moment in which a dialog that just opened ignores answers. */
export function passAnswerDelay(ms = ANSWER_DELAY_MS) {
  const now = performance.now.bind(performance);
  const clock = vi.spyOn(performance, "now").mockImplementation(() => now() + ms);
  onTestFinished(() => clock.mockRestore());
}
