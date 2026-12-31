// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { ElicitationBusyError, type ElicitationResolution, type UrlElicitation } from "../../lib/acpTypes";
import { setServerDown } from "../../lib/connectionState";
import { UrlElicitationCard } from "./UrlElicitationCard";

const launched = () => ({ opener: {} }) as unknown as Window;
const openSpy = vi.spyOn(window, "open").mockImplementation(launched);
const uaSpy = vi.spyOn(navigator, "userAgent", "get");
const location = window.location;
const locationSpy = vi.spyOn(window, "location", "get");

afterEach(() => {
  setServerDown(false);
  vi.unstubAllGlobals();
  uaSpy.mockReset();
  locationSpy.mockReturnValue(location);
  openSpy.mockClear();
  cleanup();
});

const URL_ = "https://auth.example.com/login?x=1";
const CALLBACK = "http://127.0.0.1:49152/callback?state=flow-1&code=sample-code";
const SIGN_IN = `https://auth.example.com/login?redirect_uri=${encodeURIComponent("http://127.0.0.1:49152/callback")}&state=flow-1`;

function remoteDashboard() {
  locationSpy.mockReturnValue({ ...location, hostname: "remote.example.com" });
}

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
      screen.getByRole("link", {
        name: url,
        description: "This link opens over the dashboard in the phone app. Open it, then return here to confirm.",
      }),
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

  it("opens a same-origin link normally outside the phone app", async () => {
    uaSpy.mockReturnValue("Mozilla/5.0");
    const url = `${window.location.origin}/session/1`;
    const onResolve = renderCard(url);

    expect(screen.queryByText(/opens over the dashboard/)).toBeNull();
    fireEvent.click(button("Open link"));

    expect(openSpy).toHaveBeenCalledWith(url, "_blank");
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
  });

  it("keeps remote loopback sign-in pending and retries a refused pasted address without another tab", async () => {
    remoteDashboard();
    const onResolve = renderCard(SIGN_IN);
    fireEvent.click(button("Open link"));
    expect(openSpy).toHaveBeenCalledWith(SIGN_IN, "_blank");
    expect(onResolve).not.toHaveBeenCalled();
    const input = screen.getByLabelText("Address the browser ended up on") as HTMLInputElement;
    onResolve.setStale(true);
    expect(input.disabled).toBe(true);
    expect((button("Send address") as HTMLButtonElement).disabled).toBe(true);
    onResolve.setStale(false);
    act(() => setServerDown(true));
    expect((button("Send address") as HTMLButtonElement).disabled).toBe(true);
    act(() => setServerDown(false));
    fireEvent.change(input, { target: { value: CALLBACK } });
    onResolve.mockRejectedValueOnce(
      new Error("That address belongs to another sign-in. Paste the full return address."),
    );
    fireEvent.submit(screen.getByRole("form", { name: "Return sign-in address" }));
    await screen.findByText(/That address belongs to another sign-in/);
    expect(input.value).toBe(CALLBACK);
    expect(onResolve).toHaveBeenCalledWith({ action: "open_callback", callback_url: CALLBACK });
    fireEvent.submit(screen.getByRole("form", { name: "Return sign-in address" }));
    await waitFor(() => expect(onResolve).toHaveBeenCalledTimes(2));
    expect(openSpy).toHaveBeenCalledTimes(1);
  });

  it.each([false, true])(
    "keeps remote sign-in pending with a blocked popup or native navigation (native=%s)",
    async (native) => {
      remoteDashboard();
      if (native) uaSpy.mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
      openSpy.mockReturnValueOnce(null);
      const onResolve = renderCard(SIGN_IN);
      fireEvent.click(button("Open link"));
      expect(onResolve).not.toHaveBeenCalled();
      expect(screen.getByLabelText("Address the browser ended up on")).toBeTruthy();
      fireEvent.click(button("Continue without pasting"));
      await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
    },
  );

  it.each([
    ["localhost", SIGN_IN],
    ["remote.localhost", SIGN_IN],
    ["nested.remote.localhost.", SIGN_IN],
    ["localhost.", SIGN_IN],
    ["127.0.0.2", SIGN_IN],
    ["remote.example.com", URL_],
  ])("keeps same-machine and ordinary link behavior on %s", async (hostname, url) => {
    locationSpy.mockReturnValue({ ...location, hostname });
    const onResolve = renderCard(url);
    fireEvent.click(button("Open link"));
    await waitFor(() => expect(onResolve).toHaveBeenCalledWith({ action: "open" }));
    expect(screen.queryByLabelText("Address the browser ended up on")).toBeNull();
  });

  it("does not treat a hostname containing localhost as the reserved loopback domain", () => {
    locationSpy.mockReturnValue({ ...location, hostname: "localhost.example.com" });
    renderCard(SIGN_IN);
    expect(screen.getByLabelText("Address the browser ended up on")).toBeTruthy();
  });

  it.each(["Open link", "Decline", "Cancel"])("keeps callback contention feedback for %s", async (name) => {
    const onResolve = renderCard();
    onResolve.mockRejectedValueOnce(
      new ElicitationBusyError("The sign-in address is being sent. Wait, then try again."),
    );
    fireEvent.click(button(name));
    await screen.findByText(/The sign-in address is being sent/);
    expect(screen.queryByText("Could not reach the server. Try again.")).toBeNull();
    fireEvent.click(button(name));
    await waitFor(() => expect(onResolve).toHaveBeenCalledTimes(2));
    expect(openSpy).toHaveBeenCalledTimes(name === "Open link" ? 1 : 0);
  });

  it("keeps the existing remote warning for other loopback dashboard addresses", () => {
    locationSpy.mockReturnValue({ ...location, hostname: "127.0.0.2" });
    renderCard();
    expect(screen.getByText(/This opens in your browser here/)).toBeTruthy();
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
