// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { ElicitationResolution, UrlElicitation } from "../../lib/acpTypes";
import { setServerDown } from "../../lib/connectionState";
import { UrlElicitationCard } from "./UrlElicitationCard";

const launched = () => ({ opener: {} }) as unknown as Window;
const openSpy = vi.spyOn(window, "open").mockImplementation(launched);

afterEach(() => {
  setServerDown(false);
  vi.unstubAllGlobals();
  openSpy.mockClear();
  cleanup();
});

const URL_ = "https://auth.example.com/login?x=1";

function renderCard(
  url = URL_,
  onResolve = vi.fn<(r: ElicitationResolution) => Promise<void>>().mockResolvedValue(),
  stale = false,
) {
  const elicitation: UrlElicitation = {
    mode: "url",
    nonce: "nonce-1",
    message: "Sign in to continue",
    url,
    elicitation_id: "el-1",
    requested_at: "2026-01-01T00:00:00Z",
    resolved: null,
  };
  render(<UrlElicitationCard elicitation={elicitation} stale={stale} onResolve={onResolve} />);
  return onResolve;
}

const button = (name: string) => screen.getByRole("button", { name });

describe("UrlElicitationCard", () => {
  it("shows message, host and full URL without opening anything", () => {
    renderCard();
    expect(screen.getByText("Sign in to continue")).toBeTruthy();
    expect(screen.getByText("auth.example.com")).toBeTruthy();
    expect(screen.getByText(URL_)).toBeTruthy();
    expect(screen.queryByText(/not encrypted/)).toBeNull();
    expect(openSpy).not.toHaveBeenCalled();
  });

  it("shows the normalized href that Open link opens", () => {
    renderCard("https://Example.com:443/a b");
    fireEvent.click(button("Open link"));
    const opened = openSpy.mock.calls[0][0] as string;
    expect(opened).toBe("https://example.com/a%20b");
    expect(screen.getByText(opened)).toBeTruthy();
  });

  it("opens the link from the click, then accepts with empty answers", async () => {
    const onResolve = renderCard();
    fireEvent.click(button("Open link"));
    expect(openSpy).toHaveBeenCalledWith(URL_, "_blank");
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
  });

  it("keeps the card pending and offers a manual link when the popup is blocked", () => {
    openSpy.mockReturnValueOnce(null);
    const onResolve = renderCard();
    fireEvent.click(button("Open link"));
    expect(onResolve).not.toHaveBeenCalled();
    const link = screen.getByRole("link") as HTMLAnchorElement;
    expect(link.href).toBe(URL_);
    expect(link.rel).toBe("noopener noreferrer");
    expect(screen.getByText("Your browser blocked the popup. Open the link above, then confirm.")).toBeTruthy();
    expect(button("I opened the link")).toBeTruthy();
    expect((button("Decline") as HTMLButtonElement).disabled).toBe(false);
  });

  it("keeps Open disabled and inert until the first session snapshot, but not Decline", () => {
    const onResolve = renderCard(URL_, undefined, true);
    const openButton = button("Open link") as HTMLButtonElement;
    expect(openButton.disabled).toBe(true);
    expect(screen.getByText("Waiting for the session state before the link can open.")).toBeTruthy();
    fireEvent.click(openButton);
    expect(openSpy).not.toHaveBeenCalled();
    expect(onResolve).not.toHaveBeenCalled();
    fireEvent.click(button("Decline"));
    expect(onResolve).toHaveBeenCalledWith({ action: "decline" });
  });

  it.each(["javascript:alert(1)", "file:///etc/passwd", "/relative/path"])("blocks %s", (url) => {
    const onResolve = renderCard(url);
    const openButton = button("Open link") as HTMLButtonElement;
    expect(openButton.disabled).toBe(true);
    fireEvent.click(openButton);
    expect(openSpy).not.toHaveBeenCalled();
    fireEvent.click(button("Decline"));
    expect(onResolve).toHaveBeenCalledWith({ action: "decline" });
  });

  it.each([
    ["Decline", { action: "decline" }],
    ["Cancel", { action: "cancel" }],
  ])("%s resolves without opening", (name, resolution) => {
    const onResolve = renderCard();
    fireEvent.click(button(name));
    expect(onResolve).toHaveBeenCalledWith(resolution);
    expect(openSpy).not.toHaveBeenCalled();
  });

  it("keeps the card with an error when resolution fails, and allows retry", async () => {
    const onResolve = vi
      .fn<(r: ElicitationResolution) => Promise<void>>()
      .mockRejectedValueOnce(new Error("down"))
      .mockResolvedValue();
    renderCard(URL_, onResolve);
    fireEvent.click(button("Open link"));
    await screen.findByText("Could not reach the server. Try again.");
    fireEvent.click(button("Open link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledTimes(2));
  });

  it("launches the link only once when Open is retried after a failed submit", async () => {
    const onResolve = vi
      .fn<(r: ElicitationResolution) => Promise<void>>()
      .mockRejectedValueOnce(new Error("down"))
      .mockResolvedValue();
    renderCard(URL_, onResolve);
    fireEvent.click(button("Open link"));
    await screen.findByText("Could not reach the server. Try again.");
    fireEvent.click(button("Open link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledTimes(2));
    expect(openSpy).toHaveBeenCalledTimes(1);
  });
});
