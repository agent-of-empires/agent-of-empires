import { expect, it, vi } from "vitest";
import { onSendFailure, openTranscript, reportSendFailure } from "./sendFailure";

it("stays silent until the last transcript of the Session in view closes", () => {
  const listener = vi.fn();
  const stop = onSendFailure(listener);
  const closeFirst = openTranscript("a");
  const closeSecond = openTranscript("a");
  closeFirst();
  reportSendFailure("a", true);
  expect(listener).not.toHaveBeenCalled();
  closeSecond();
  reportSendFailure("a", true);
  expect(listener).toHaveBeenCalledExactlyOnceWith("a", true);
  stop();
});
