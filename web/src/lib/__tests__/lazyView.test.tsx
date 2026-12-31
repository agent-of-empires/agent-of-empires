// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { lazyView } from "../lazyView";

describe("lazyView", () => {
  it("keeps a failed chunk load local to the view", async () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const View = lazyView(() => Promise.reject(new Error("chunk failed")), <div>loading</div>);
    render(
      <>
        <div>sibling</div>
        <View />
      </>,
    );
    expect(await screen.findByText("Couldn't load this view.")).toBeTruthy();
    expect(screen.getByText("sibling")).toBeTruthy();
    errSpy.mockRestore();
  });
});
