// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@testing-library/react";

const fetchCityHallBundle = vi.fn<[], Promise<string>>();

vi.mock("../../../lib/api", () => ({
  fetchCityHallBundle: () => fetchCityHallBundle(),
}));

// Imported after the mock is registered.
import { CityHallSettings } from "../CityHallSettings";

const BUNDLE = 'schema_version = 1\n\n[[projects]]\nname = "demo"\nremote = "https://example.com/demo.git"\n';

beforeEach(() => {
  fetchCityHallBundle.mockReset();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("CityHallSettings contract", () => {
  it("shows and downloads exactly the fetched bytes, only once generated", async () => {
    fetchCityHallBundle.mockResolvedValue(BUNDLE);
    const blobs: Blob[] = [];
    // jsdom implements neither createObjectURL nor an anchor click that
    // navigates, so record what would have been handed to the browser.
    const createObjectURL = vi.fn((blob: Blob) => {
      blobs.push(blob);
      return "blob:stub";
    });
    vi.stubGlobal("URL", {
      ...URL,
      createObjectURL,
      revokeObjectURL: vi.fn(),
    });

    const { getByTestId, findByText, queryByText, container } = render(<CityHallSettings />);
    // Download and Copy would produce an empty file before a bundle is fetched.
    expect(queryByText(/Download/)).toBeNull();
    expect(queryByText("Copy")).toBeNull();
    fireEvent.click(getByTestId("cityhall-export"));
    const download = await findByText(/Download cityhall.toml/);
    expect(container.querySelector("pre")?.textContent).toContain('name = "demo"');
    expect(getByTestId("cityhall-export").textContent).toBe("Regenerate");
    fireEvent.click(download);

    expect(blobs).toHaveLength(1);
    expect(await blobs[0].text()).toBe(BUNDLE);
    expect(blobs[0].type).toBe("application/toml");
  });
});
