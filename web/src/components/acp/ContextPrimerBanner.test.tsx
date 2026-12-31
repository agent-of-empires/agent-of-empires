// @vitest-environment jsdom
//
// After a context reset the banner offers a recap of the prior turns.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

vi.mock("../../lib/api", () => ({
  fetchContextPrimer: vi.fn(),
}));

import { ContextPrimerBanner } from "./ContextPrimerBanner";
import { fetchContextPrimer } from "../../lib/api";

const mockFetch = vi.mocked(fetchContextPrimer);

const AVAILABLE = { resetSeq: 7, reason: "session/load" };
const primer = (text: string) => ({
  primer: text,
  included_event_count: text ? 4 : 0,
  included_turn_count: text ? 2 : 0,
  truncated: false,
  max_chars: 4000,
  unprocessed_prompt: null,
});

function mount(props?: Partial<React.ComponentProps<typeof ContextPrimerBanner>>) {
  const onInsertPrimer = vi.fn();
  const onDismiss = vi.fn();
  const utils = render(
    <ContextPrimerBanner
      sessionId="s-1"
      available={AVAILABLE}
      onInsertPrimer={onInsertPrimer}
      onDismiss={onDismiss}
      {...props}
    />,
  );
  return { onInsertPrimer, onDismiss, ...utils };
}

beforeEach(() => {
  mockFetch.mockReset();
});

afterEach(() => {
  cleanup();
});

describe("ContextPrimerBanner", () => {
  it("fetches the primer for the session and reset seq, inserts it, and dismisses", async () => {
    mockFetch.mockResolvedValueOnce(primer("recap text"));
    const { getByText, onInsertPrimer, onDismiss } = mount();
    fireEvent.click(getByText(/Resume with prior context/i));
    await waitFor(() => expect(onInsertPrimer).toHaveBeenCalledWith("recap text"));
    expect(mockFetch).toHaveBeenCalledExactlyOnceWith("s-1", 7, expect.anything());
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });
});
