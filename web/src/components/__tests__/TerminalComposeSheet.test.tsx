// @vitest-environment jsdom

import { StrictMode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { TerminalComposeSheet } from "../TerminalComposeSheet";
import { ToastBusBridge, ToastProvider } from "../Toasts";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import { getComposeDraft, setComposeDraft } from "../../lib/terminalComposeDrafts";

afterEach(() => {
  vi.restoreAllMocks();
  cleanup();
  window.localStorage.clear();
  toastBus.handler = null;
});

const MINIMIZE = "Minimize. Your draft is kept";

function renderSheet(draftKey: string, delivered = true, completionFiles?: string[]) {
  const onSubmit = vi.fn<(text: string) => boolean>(() => delivered);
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
      completionFiles={completionFiles}
    />,
  );
  const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
  const type = (value: string) => fireEvent.input(text, { target: { value } });
  return { ...utils, onSubmit, onClose, text, type };
}

describe("TerminalComposeSheet", () => {
  it("Send pastes the draft with Enter, drops the keyboard, then clears it", () => {
    const first = renderSheet("deliver");
    expect(document.activeElement).toBe(first.text);
    expect(screen.getByRole("button", { name: "Send" })).toHaveProperty("disabled", true);

    first.type("fix the\nbug");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(first.onSubmit.mock.calls).toEqual([["fix the\nbug"]]);
    expect(first.onClose).toHaveBeenCalledWith(false);
    expect(document.activeElement === first.text).toBe(false);
    first.unmount();

    expect(renderSheet("deliver").text.value).toBe("");
  });

  it("keeps the draft per terminal and drops the keyboard across minimize, a swipe down, backdrop, and Escape", () => {
    const sheet = renderSheet("keep-a");
    const typingAtClose: boolean[] = [];
    sheet.onClose.mockImplementation(() => {
      typingAtClose.push(document.activeElement === sheet.text);
      sheet.text.focus();
    });
    expect(screen.getByRole("dialog", { name: "Compose a message to api" })).toBeTruthy();
    sheet.type("half written");
    for (const name of [MINIMIZE, "Discard draft"]) {
      expect(fireEvent.mouseDown(screen.getByRole("button", { name })), `${name} keeps focus mid-tap`).toBe(false);
    }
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
    expect(typingAtClose).toEqual([false, false, false, false]);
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
    expect(getComposeDraft("discard"), "discarded").toBe("");

    undo!();
    const back = renderSheet("discard");
    expect(back.text.value).toBe(draft);
    expect([back.text.selectionStart, back.text.selectionEnd]).toEqual([draft.length, draft.length]);
  });

  it("drops a discard's Undo, toast and all, once the draft is written or Compose opens again, so it never replaces a newer draft", () => {
    const undos: Array<() => boolean | void> = [];
    const dismissed: Array<ReturnType<typeof vi.fn>> = [];
    const infoAction = vi.fn((_message: string, _label: string, onAction: () => boolean | void) => {
      undos.push(onAction);
      const dismiss = vi.fn();
      dismissed.push(dismiss);
      return dismiss;
    });
    toastBus.handler = { infoAction } as unknown as ToastApi;
    const first = renderSheet("stale-undo");
    first.type("draft A");
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    first.unmount();
    expect(dismissed[0], "still on offer").not.toHaveBeenCalled();

    const second = renderSheet("stale-undo");
    expect(dismissed[0], "reopening dismisses the toast").toHaveBeenCalled();
    second.type("draft B");
    fireEvent.click(screen.getByRole("button", { name: MINIMIZE }));
    second.unmount();
    undos[0]!();
    expect(getComposeDraft("stale-undo"), "newer draft kept").toBe("draft B");

    const third = renderSheet("stale-undo");
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    third.unmount();
    setComposeDraft("stale-undo", "typed in another way");
    expect(dismissed[1], "a write dismisses the toast").toHaveBeenCalled();
    setComposeDraft("stale-undo", "");
    undos[1]!();
    expect(getComposeDraft("stale-undo"), "written since, though empty again").toBe("");
  });

  it("dismisses a live discard toast when Compose opens, after the render rather than during it, under StrictMode", () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const app = (open: boolean) => (
      <StrictMode>
        <ToastProvider>
          <ToastBusBridge />
          {open && (
            <TerminalComposeSheet
              readOnly={false}
              draftKey="strict"
              title="api"
              bottomInset={0}
              onSubmit={() => true}
              notSentReason=""
              canSend
              onClose={() => {}}
            />
          )}
        </ToastProvider>
      </StrictMode>
    );
    const { rerender } = render(app(true));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "gone soon" } });
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    rerender(app(false));
    expect(screen.getByText("Draft discarded")).toBeTruthy();

    rerender(app(true));
    expect(screen.queryByText("Draft discarded"), "opening dismissed it").toBeNull();
    expect(errors.mock.calls.flat().join(" ")).not.toMatch(/Cannot update a component/);
  });

  it.each(["Send", "Discard draft"])(
    "%s from a sheet left open in another tab keeps the newer draft that tab saved",
    (action) => {
      toastBus.handler = { infoAction: vi.fn(() => () => {}) } as unknown as ToastApi;
      setComposeDraft("two-tabs", "older");
      const sheet = renderSheet("two-tabs");
      expect(sheet.text.value).toBe("older");
      // The other tab edits and minimizes: only storage changes here.
      window.localStorage.setItem("two-tabs", "newer");
      window.dispatchEvent(new StorageEvent("storage", { key: "two-tabs", newValue: "newer" }));

      fireEvent.click(screen.getByRole("button", { name: action }));
      expect(sheet.onClose).toHaveBeenCalled();
      expect(getComposeDraft("two-tabs")).toBe("newer");
      // An Undo would write the older text back over the newer draft.
      expect(toastBus.handler!.infoAction, "no Undo offered").not.toHaveBeenCalled();
    },
  );

  it("keeps a draft the browser won't store until a reload, and says so instead of Draft saved", () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    const sheet = renderSheet("unstored");
    expect(screen.getByText(/^Draft saved/)).toBeTruthy();
    sheet.type("not stored");
    expect(screen.getByText(/^Draft kept until you reload/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: MINIMIZE }));
    sheet.unmount();

    expect(renderSheet("unstored").text.value).toBe("not stored");
    expect(screen.getByText(/^Draft kept until you reload/)).toBeTruthy();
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
    expect(sheet.onSubmit).toHaveBeenCalledWith("still here");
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
    expect(sheet.onSubmit).toHaveBeenCalledWith("go");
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

    // Mid-sheet Tab is left to the browser: Shift+Tab from the textarea, with or without a draft.
    sheet.text.focus();
    expect(fireEvent.keyDown(sheet.text, { key: "Tab", shiftKey: true })).toBe(true);
  });

  it("closes on Escape from every control and keeps the draft", () => {
    const sheet = renderSheet("escape-all");
    sheet.type("keep me");
    for (const name of [MINIMIZE, "Discard draft", "Send"]) {
      fireEvent.keyDown(screen.getByRole("button", { name }), { key: "Escape" });
    }
    expect(sheet.onClose.mock.calls).toEqual([[false], [false], [false]]);
    sheet.unmount();
    expect(renderSheet("escape-all").text.value).toBe("keep me");
  });
});

describe("TerminalComposeSheet shell completion", () => {
  const FILES = ["src/main.rs", "src/lib.rs"];
  const options = () =>
    screen.queryAllByRole("option").map((o) => [o.firstChild?.textContent, o.getAttribute("aria-selected")]);

  it("completes a single candidate in place on Tab or Complete, keeping the suffix and sending nothing", () => {
    const sheet = renderSheet("complete-one", true, FILES);
    sheet.type("git stat");
    expect(fireEvent.keyDown(sheet.text, { key: "Tab" }), "Tab taken").toBe(false);
    expect(sheet.text.value).toBe("git status ");
    expect(getComposeDraft("complete-one")).toBe("git status ");

    sheet.type("cat src/m --x");
    sheet.text.setSelectionRange("cat src/m".length, "cat src/m".length);
    fireEvent.click(screen.getByRole("button", { name: "Completion" }));
    expect(sheet.text.value).toBe("cat src/main.rs --x");
    expect(document.activeElement).toBe(sheet.text);
    expect(sheet.onSubmit).not.toHaveBeenCalled();
    expect(sheet.onClose).not.toHaveBeenCalled();
  });

  it("lists several candidates for arrows and Enter, and the first Escape closes only the list", () => {
    const sheet = renderSheet("complete-many", true, FILES);
    sheet.type("git s");
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    expect(options()).toEqual([
      ["show", "true"],
      ["stash", "false"],
      ["status", "false"],
      ["switch", "false"],
    ]);
    fireEvent.keyDown(sheet.text, { key: "ArrowUp" });
    expect(options().at(-1)).toEqual(["switch", "true"]);
    fireEvent.keyDown(sheet.text, { key: "Escape" });
    expect(options()).toEqual([]);
    expect(sheet.onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(sheet.text, { key: "Tab" });
    fireEvent.keyDown(sheet.text, { key: "ArrowDown" });
    expect(fireEvent.keyDown(sheet.text, { key: "Enter" }), "Enter inserts, no newline").toBe(false);
    expect(sheet.text.value).toBe("git stash ");

    sheet.type("git s");
    fireEvent.click(screen.getByRole("button", { name: "Completion" }));
    fireEvent.click(screen.getByRole("option", { name: /status/ }));
    expect(sheet.text.value).toBe("git status ");
    expect(sheet.onSubmit).not.toHaveBeenCalled();
  });

  it("drops a list made stale by an edit or caret move, and leaves composing keys and plain Tab alone", () => {
    const sheet = renderSheet("complete-stale", true, FILES);
    sheet.type("git s");
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    sheet.type("git sw");
    expect(options(), "an edit closes it").toEqual([]);

    sheet.type("git s");
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    expect(options(), "listed before the caret moves").toHaveLength(4);
    // React 19 derives onSelect from selectionchange and keyup on the focused element, not the native select event.
    expect(document.activeElement).toBe(sheet.text);
    sheet.text.setSelectionRange(1, 1);
    fireEvent(document, new Event("selectionchange"));
    fireEvent.keyUp(sheet.text, { key: "ArrowLeft" });
    expect(options(), "a caret move closes it").toEqual([]);

    sheet.text.setSelectionRange(5, 5);
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    // A change no event reported, such as a mid-tap dictation insert, still blocks the stale choice.
    sheet.text.value = "git sx";
    sheet.text.setSelectionRange(5, 5);
    fireEvent.click(screen.getByRole("option", { name: /status/ }));
    expect(sheet.text.value).toBe("git sx");

    sheet.type("git stat");
    expect(fireEvent.keyDown(sheet.text, { key: "Tab", keyCode: 229 }), "IME composing").toBe(true);
    for (const mod of ["shiftKey", "altKey", "ctrlKey", "metaKey"]) {
      expect(fireEvent.keyDown(sheet.text, { key: "Tab", [mod]: true }), `${mod}+Tab left alone`).toBe(true);
    }
    expect(sheet.text.value, "no modified Tab completed").toBe("git stat");
  });

  it("runs the Completion action on every plain Tab, keeping focus and saying when nothing matches", () => {
    const sheet = renderSheet("tab-no-match", true, FILES);
    const NO_MATCH = /^No suggestions\./;
    for (const draft of ["", "zzzq"]) {
      sheet.type(draft);
      expect(screen.queryByText(NO_MATCH), "an edit clears the notice").toBeNull();
      expect(fireEvent.keyDown(sheet.text, { key: "Tab" }), `Tab taken with ${JSON.stringify(draft)}`).toBe(false);
      expect(document.activeElement).toBe(sheet.text);
      expect(screen.getByText(NO_MATCH)).toBeTruthy();
      expect(sheet.text.value).toBe(draft);
    }

    sheet.type("git stat");
    sheet.text.setSelectionRange(0, 3);
    expect(fireEvent.keyDown(sheet.text, { key: "Tab" }), "selected text").toBe(false);
    expect(document.activeElement).toBe(sheet.text);
    expect(screen.getByText(NO_MATCH)).toBeTruthy();
    expect(sheet.text.value).toBe("git stat");

    sheet.text.setSelectionRange(8, 8);
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    expect(sheet.text.value, "the same Tab completes once it can").toBe("git status ");
    expect(screen.queryByText(NO_MATCH)).toBeNull();
    expect(sheet.onSubmit).not.toHaveBeenCalled();
    expect(sheet.onClose).not.toHaveBeenCalled();
  });

  it("cycles open choices on repeated Tab like ArrowDown, then Enter inserts", () => {
    const sheet = renderSheet("tab-cycle", true, FILES);
    sheet.type("git s");
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    const selected = () => options().find(([, s]) => s === "true")?.[0];
    const seen = [selected()];
    for (let i = 0; i < 4; i++) {
      expect(fireEvent.keyDown(sheet.text, { key: "Tab" })).toBe(false);
      seen.push(selected());
    }
    expect(seen).toEqual(["show", "stash", "status", "switch", "show"]);
    expect(document.activeElement).toBe(sheet.text);
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    fireEvent.keyDown(sheet.text, { key: "Enter" });
    expect(sheet.text.value).toBe("git stash ");
  });

  it("Clear empties the draft in place, keeps the sheet open and focused, and sends nothing", () => {
    const sheet = renderSheet("clear", false, FILES);
    const clear = screen.getByRole("button", { name: "Clear" });
    expect(clear).toHaveProperty("disabled", true);
    sheet.type("git s");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(screen.getByRole("alert")).toBeTruthy();
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    expect(options()).toHaveLength(4);

    expect(fireEvent.mouseDown(clear), "keeps focus mid-tap").toBe(false);
    fireEvent.click(clear);
    expect(sheet.text.value).toBe("");
    expect(getComposeDraft("clear")).toBe("");
    expect(document.activeElement).toBe(sheet.text);
    expect(options()).toEqual([]);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(clear).toHaveProperty("disabled", true);
    expect(screen.getByRole("button", { name: "Discard draft" }), "Discard stays").toBeTruthy();
    expect(sheet.onClose).not.toHaveBeenCalled();
    expect(sheet.onSubmit, "only the refused Send").toHaveBeenCalledTimes(1);

    sheet.type("zzzq");
    fireEvent.keyDown(sheet.text, { key: "Tab" });
    expect(screen.getByText(/^No suggestions/)).toBeTruthy();
    fireEvent.click(clear);
    expect(screen.queryByText(/^No suggestions/)).toBeNull();
    sheet.unmount();
    expect(renderSheet("clear", true, FILES).text.value, "cleared draft persists").toBe("");
  });

  it("Clear keeps a newer draft another tab saved", () => {
    setComposeDraft("clear-two-tabs", "older");
    const sheet = renderSheet("clear-two-tabs", true, FILES);
    window.localStorage.setItem("clear-two-tabs", "newer");
    window.dispatchEvent(new StorageEvent("storage", { key: "clear-two-tabs", newValue: "newer" }));
    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(sheet.text.value).toBe("");
    expect(getComposeDraft("clear-two-tabs")).toBe("newer");
    expect(sheet.onClose).not.toHaveBeenCalled();
  });

  it("is absent without completion files, as for an agent", () => {
    renderSheet("complete-agent");
    expect(screen.queryByRole("button", { name: "Completion" })).toBeNull();
    expect(screen.queryByText(/Tab completes/)).toBeNull();
  });
});
