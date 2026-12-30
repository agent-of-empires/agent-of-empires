// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { ElicitationResolution, UrlElicitation } from "../../lib/acpTypes";
import { setServerDown } from "../../lib/connectionState";
import { UrlElicitationCard } from "./UrlElicitationCard";

const launched = () => ({ opener: {} }) as unknown as Window;
const openSpy = vi.spyOn(window, "open").mockImplementation(launched);
const uaSpy = vi.spyOn(navigator, "userAgent", "get");

afterEach(() => {
  setServerDown(false);
  vi.unstubAllGlobals();
  uaSpy.mockReset();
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
  const card = (stale: boolean) => <UrlElicitationCard elicitation={elicitation} stale={stale} onResolve={onResolve} />;
  const { rerender } = render(card(stale));
  return Object.assign(onResolve, { setStale: (next: boolean) => rerender(card(next)) });
}

const button = (name: string) => screen.getByRole("button", { name });

describe("UrlElicitationCard", () => {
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
    expect((openSpy.mock.results[0].value as Window).opener).toBeNull();
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
  });

  it("keeps the card pending and offers a manual link when the popup is blocked", () => {
    openSpy.mockReturnValueOnce(null);
    const onResolve = renderCard();
    fireEvent.click(button("Open link"));
    expect(onResolve).not.toHaveBeenCalled();
    const hint = "Your browser blocked the popup. Open the link above, then confirm.";
    onResolve.setStale(true);
    expect(screen.queryByText(hint)).toBeNull();
    onResolve.setStale(false);
    expect(screen.getByText(hint)).toBeTruthy();
    const link = screen.getByRole("link") as HTMLAnchorElement;
    expect(link.href).toBe(URL_);
    expect(link.rel).toBe("noopener noreferrer");
    expect(button("I opened the link")).toBeTruthy();
    expect((button("Decline") as HTMLButtonElement).disabled).toBe(false);
  });

  it("takes the link as opened in the phone app, where window.open always answers null", async () => {
    uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    openSpy.mockReturnValueOnce(null);
    const onResolve = renderCard();
    fireEvent.click(button("Open link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
    expect(screen.queryByText(/blocked the popup/)).toBeNull();
  });

  it("offers manual confirmation for an address of this server in the phone app", async () => {
    uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    const url = `${window.location.origin}/session/1`;
    const onResolve = renderCard(url);

    expect(
      screen.getByText("This link opens over the dashboard in the phone app. Open it, then return here to confirm."),
    ).toBeTruthy();
    expect(screen.queryByText(/blocked the popup/)).toBeNull();
    expect(openSpy).not.toHaveBeenCalled();
    expect(onResolve).not.toHaveBeenCalled();

    const link = screen.getByRole("link") as HTMLAnchorElement;
    expect(link.href).toBe(url);
    expect(link.target).toBe("_blank");
    expect(link.rel).toBe("noopener noreferrer");

    fireEvent.click(button("I opened the link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
    expect(onResolve).toHaveBeenCalledTimes(1);
    expect(openSpy).not.toHaveBeenCalled();
  });

  it("keeps manual confirmation available after returning to the dashboard", async () => {
    uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    const url = `${window.location.origin}/session/1`;
    const onResolve = renderCard(url);

    expect(button("I opened the link")).toBeTruthy();
    expect(onResolve).not.toHaveBeenCalled();

    cleanup();
    await Promise.resolve();

    renderCard(url, onResolve);

    expect((screen.getByRole("link") as HTMLAnchorElement).href).toBe(url);
    expect(onResolve).not.toHaveBeenCalled();
    expect(openSpy).not.toHaveBeenCalled();

    fireEvent.click(button("I opened the link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
    expect(onResolve).toHaveBeenCalledTimes(1);
  });

  it("keeps native same-origin confirmation disabled while the session is stale", () => {
    uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    const onResolve = renderCard(`${window.location.origin}/session/1`, undefined, true);

    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.queryByText(/opens over the dashboard/)).toBeNull();

    const confirm = button("I opened the link") as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);
    expect(onResolve).not.toHaveBeenCalled();

    onResolve.setStale(false);

    expect(screen.getByRole("link")).toBeTruthy();
    expect((button("I opened the link") as HTMLButtonElement).disabled).toBe(false);
  });

  it("does not confirm a native same-origin link while offline", () => {
    uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    setServerDown(true);
    const onResolve = renderCard(`${window.location.origin}/session/1`);

    const confirm = button("I opened the link") as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);

    expect(onResolve).not.toHaveBeenCalled();
    expect(openSpy).not.toHaveBeenCalled();
  });

  it("opens a same-origin link normally outside the phone app", async () => {
    uaSpy.mockReturnValue("Mozilla/5.0");
    const url = `${window.location.origin}/session/1`;
    const onResolve = renderCard(url);

    expect(screen.queryByText(/opens over the dashboard/)).toBeNull();
    fireEvent.click(button("Open link"));

    expect(openSpy).toHaveBeenCalledWith(url, "_blank");
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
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
});
