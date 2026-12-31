// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";

import { WorkingSpinner } from "../WorkingSpinner";

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

interface SpinnerOpts {
  stalledSecs: number;
  tool: string | null;
  thinking?: boolean;
  cancelling?: boolean;
  cancelEscalatesAt?: string | null;
  compacting?: boolean;
}

function renderSpinner(opts: SpinnerOpts) {
  const ref = { current: Date.now() - opts.stalledSecs * 1000 } as React.RefObject<number>;
  const onForceEndTurn = vi.fn().mockResolvedValue(undefined);
  render(
    <WorkingSpinner
      thinking={opts.thinking ?? false}
      tool={opts.tool}
      cancelling={opts.cancelling ?? false}
      cancelEscalatesAt={opts.cancelEscalatesAt ?? null}
      compacting={opts.compacting ?? false}
      lastActivityRef={ref}
      onForceEndTurn={onForceEndTurn}
    />,
  );
  // One watchdog tick so the label and buttons settle.
  act(() => {
    vi.advanceTimersByTime(1100);
  });
  return { onForceEndTurn };
}

describe("WorkingSpinner", () => {
  it("renders an escalation countdown and Force stop invokes the handler", () => {
    const { onForceEndTurn } = renderSpinner({
      stalledSecs: 1,
      tool: "Terminal",
      cancelling: true,
      cancelEscalatesAt: new Date(Date.now() + 8000).toISOString(),
    });
    expect(screen.getByText(/stopping… \(force in \d+s\)/i)).toBeTruthy();
    screen.getByRole("button", { name: /force stop/i }).click();
    expect(onForceEndTurn).toHaveBeenCalledTimes(1);
  });
});
