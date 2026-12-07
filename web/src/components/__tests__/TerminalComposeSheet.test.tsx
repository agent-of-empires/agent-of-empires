// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { TerminalComposeSheet } from "../TerminalComposeSheet";
import { toastBus, type ToastApi } from "../../lib/toastBus";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  toastBus.handler = null;
});

const MINIMIZE = "Minimize. Your draft is kept";

function renderSheet(draftKey: string, delivered = true) {
  const onSubmit = vi.fn<(text: string, submit: boolean) => boolean>(() => delivered);
  const onClose = vi.fn<(refocusTerminal: boolean) => void>();
  const utils = render(
    <TerminalComposeSheet
      readOnly={false}
      draftKey={draftKey}
      title="api"
      bottomInset={0}
      onSubmit={onSubmit}
      notSentReason="Not sent: terminal not connected."
      canSend={false}
      onClose={onClose}
    />,
  );
  const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
  const type = (value: string) => fireEvent.input(text, { target: { value } });
  return { ...utils, onSubmit, onClose, text, type };
}

describe("TerminalComposeSheet", () => {
  it.each([
    ["Send", true],
    ["Insert", false],
  ])("%s pastes the draft with submit=%s, then clears it", (action, submit) => {
    const key = `deliver-${action}`;
    const first = renderSheet(key);
    expect(document.activeElement).toBe(first.text);
    expect(screen.getByRole("button", { name: action })).toHaveProperty("disabled", true);

    first.type("fix the\nbug");
    fireEvent.click(screen.getByRole("button", { name: action }));
    expect(first.onSubmit.mock.calls).toEqual([["fix the\nbug", submit]]);
    // Only Insert keeps the keyboard up for the terminal.
    expect(first.onClose).toHaveBeenCalledWith(!submit);
    expect(document.activeElement === first.text).toBe(!submit);
    first.unmount();

    expect(renderSheet(key).text.value).toBe("");
  });

  it("keeps the draft per terminal across minimize, a swipe down, backdrop, and Escape", () => {
    const sheet = renderSheet("keep-a");
    expect(screen.getByRole("dialog", { name: "Compose a message to api" })).toBeTruthy();
    sheet.type("half written");
    fireEvent.click(screen.getByRole("button", { name: MINIMIZE }));
    const header = screen.getByRole("button", { name: MINIMIZE }).closest(".touch-none")!;
    const swipe = (dy: number) => {
      fireEvent.touchStart(header, { touches: [{ clientY: 100 }] });
      fireEvent.touchEnd(header, { changedTouches: [{ clientY: 100 + dy }] });
    };
    swipe(30);
    expect(sheet.onClose, "a short drag springs back").toHaveBeenCalledTimes(1);
    swipe(120);
    fireEvent.click(document.querySelector("[data-compose-backdrop]")!);
    fireEvent.keyDown(sheet.text, { key: "Escape" });
    expect(sheet.onClose.mock.calls).toEqual([[false], [false], [false], [false]]);
    expect(sheet.onSubmit).not.toHaveBeenCalled();
    sheet.unmount();

    expect(renderSheet("keep-a").text.value).toBe("half written");
    cleanup();
    expect(renderSheet("keep-b").text.value).toBe("");
  });

  it("discards the draft from the bin, and Undo brings back the exact text with the caret at the end", () => {
    let undo: (() => boolean | void) | undefined;
    const infoAction = vi.fn((_message: string, _label: string, onAction: () => boolean | void) => {
      undo = onAction;
      return () => {};
    });
    toastBus.handler = { infoAction } as unknown as ToastApi;
    const sheet = renderSheet("discard");
    expect(screen.getByRole("button", { name: "Discard draft" })).toHaveProperty("disabled", true);
    const draft = "first line\n  second line  ";
    sheet.type(draft);
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    expect(sheet.onClose).toHaveBeenCalledWith(false);
    expect(infoAction).toHaveBeenCalledWith("Draft discarded", "Undo", expect.any(Function));
    sheet.unmount();
    expect(renderSheet("discard").text.value, "discarded").toBe("");
    cleanup();

    undo!();
    const back = renderSheet("discard");
    expect(back.text.value).toBe(draft);
    expect([back.text.selectionStart, back.text.selectionEnd]).toEqual([draft.length, draft.length]);
  });

  it("keeps the reason given at the refusal while Send still can't work, and drops it once Send would", () => {
    const sheet = renderSheet("reason-snapshot", false);
    sheet.type("hello");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    const rerender = (notSentReason: string, canSend: boolean) =>
      sheet.rerender(
        <TerminalComposeSheet
          readOnly={false}
          draftKey="reason-snapshot"
          title="api"
          bottomInset={0}
          onSubmit={sheet.onSubmit}
          notSentReason={notSentReason}
          canSend={canSend}
          onClose={sheet.onClose}
        />,
      );
    rerender("Not sent. Take control to type.", false);
    expect(screen.getByRole("alert").textContent, "still refused").toBe("Not sent: terminal not connected.");
    rerender("Not sent. Take control to type.", true);
    expect(screen.queryByRole("alert"), "Send would work").toBeNull();
    expect(sheet.text.value, "draft kept").toBe("hello");
  });

  it("stays open with the draft and says why when the pane cannot take the paste, until the next edit", () => {
    const sheet = renderSheet("undelivered", false);
    sheet.type("still here");
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(sheet.onSubmit).toHaveBeenCalledWith("still here", true);
    expect(sheet.onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toBe("Not sent: terminal not connected.");
    sheet.type("still here!");
    expect(screen.queryByRole("alert")).toBeNull();
    sheet.type("still here");
    sheet.unmount();
    expect(renderSheet("undelivered").text.value).toBe("still here");
  });

  it("sends on Ctrl or Cmd+Enter, keeping the terminal focused, and leaves a plain Enter as a newline", () => {
    const sheet = renderSheet("chord");
    sheet.type("go");
    expect(fireEvent.keyDown(sheet.text, { key: "Enter" })).toBe(true);
    expect(sheet.onSubmit).not.toHaveBeenCalled();
    fireEvent.keyDown(sheet.text, { key: "Enter", metaKey: true });
    expect(sheet.onSubmit).toHaveBeenCalledWith("go", true);
    expect(sheet.onClose).toHaveBeenCalledWith(true);
  });

  it.each([
    ["empty", "", "Message"],
    ["nonempty", "draft", "Send"],
  ])("wraps Tab and Shift+Tab inside the sheet with a %s draft", (_name, draft, lastName) => {
    const sheet = renderSheet(`wrap-${_name}`);
    if (draft) sheet.type(draft);
    const first = screen.getByRole("button", { name: MINIMIZE });
    const last = lastName === "Message" ? sheet.text : screen.getByRole("button", { name: lastName });

    last.focus();
    expect(fireEvent.keyDown(last, { key: "Tab" })).toBe(false);
    expect(document.activeElement).toBe(first);

    expect(fireEvent.keyDown(first, { key: "Tab", shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(last);

    // Mid-sheet Tab is left to the browser.
    sheet.text.focus();
    if (draft) expect(fireEvent.keyDown(sheet.text, { key: "Tab", shiftKey: true })).toBe(true);
  });

  it("closes on Escape from every control and keeps the draft", () => {
    const sheet = renderSheet("escape-all");
    sheet.type("keep me");
    for (const name of [MINIMIZE, "Discard draft", "Insert", "Send"]) {
      fireEvent.keyDown(screen.getByRole("button", { name }), { key: "Escape" });
    }
    expect(sheet.onClose.mock.calls).toEqual([[false], [false], [false], [false]]);
    sheet.unmount();
    expect(renderSheet("escape-all").text.value).toBe("keep me");
  });
});
