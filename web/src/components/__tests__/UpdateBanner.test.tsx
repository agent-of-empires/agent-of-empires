// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, waitFor } from "@testing-library/react";

import { UpdateBanner } from "../UpdateBanner";
import { useUpdateBanner } from "../../hooks/useUpdateBanner";
import type { UpdateStatus } from "../../lib/api";

const fetchUpdateStatus = vi.fn();

vi.mock("../../lib/api", () => ({
  fetchUpdateStatus: (...args: unknown[]) => fetchUpdateStatus(...args),
}));

function makeStatus(overrides?: Partial<UpdateStatus>): UpdateStatus {
  return {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "1.1.0",
    update_available: true,
    release_url: null,
    error: null,
    dismissed_version: null,
    ...overrides,
  };
}

beforeEach(() => {
  fetchUpdateStatus.mockReset();
});

afterEach(() => {
  cleanup();
});

function Banner() {
  const update = useUpdateBanner();
  return update && <UpdateBanner status={update.status} onDismiss={update.dismiss} />;
}

describe("UpdateBanner", () => {
  // "off" mode has no separate client path: the server reports update_available: false, so only "auto" is
  // special-cased here.
  it.each([
    ["no update is available", { update_available: false }],
    ["auto mode handles the install", { update_check_mode: "auto" }],
    ["the version was already dismissed server-side", { dismissed_version: "1.1.0" }],
  ] as [string, Partial<UpdateStatus>][])("renders nothing when %s", async (_name, overrides) => {
    fetchUpdateStatus.mockResolvedValue(makeStatus(overrides));
    const { container } = render(<Banner />);
    await waitFor(() => expect(fetchUpdateStatus).toHaveBeenCalled());
    expect(container.querySelector('[aria-label^="Update available"]')).toBeNull();
  });
});
