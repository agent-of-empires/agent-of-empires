// @vitest-environment jsdom
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { FileContextMenu, type PathMenuState } from "../FileContextMenu";
import { closeOtherContextMenus, menuBus } from "../../../lib/menuBus";
import { toastBus } from "../../../lib/toastBus";
import { makeToast } from "../../__tests__/toastFixture";

function stubClipboard(secure: boolean, execResult = true) {
  Object.defineProperty(window, "isSecureContext", { value: secure, configurable: true });
  const writeText = vi.fn().mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", { value: secure ? { writeText } : undefined, configurable: true });
  const execCommand = vi.fn<typeof document.execCommand>().mockReturnValue(execResult);
  const ownExecCommand = Object.getOwnPropertyDescriptor(document, "execCommand");
  document.execCommand = execCommand;
  onTestFinished(() => {
    if (ownExecCommand) Object.defineProperty(document, "execCommand", ownExecCommand);
    else Reflect.deleteProperty(document, "execCommand");
  });
  return { writeText, execCommand, toast: stubToast() };
}

function stubTab() {
  const tab = { location: { href: "" }, close: vi.fn() };
  const open = vi.fn(() => tab);
  vi.stubGlobal("open", open);
  return tab;
}

function stubToast() {
  const toast = { push: vi.fn(), info: vi.fn(), error: vi.fn() };
  toastBus.handler = makeToast(toast);
  return toast;
}

function openMenu(menu: Partial<PathMenuState> = {}) {
  const onClose = vi.fn();
  render(<FileContextMenu menu={{ x: 12, y: 34, path: "src/app/foo.rs", ...menu }} onClose={onClose} />);
  return onClose;
}

const settle = () =>
  act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });

const clickCopy = async () => {
  fireEvent.click(screen.getByText("Copy relative path"));
  await settle();
};

// Dismiss listeners attach on the next frame so the opening right-click does not close the menu.
const flushFrame = () =>
  act(async () => {
    await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
  });

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  toastBus.handler = null;
});

describe("FileContextMenu", () => {
  it("copies via the clipboard API, closes once, and confirms", async () => {
    const { writeText, toast } = stubClipboard(true);
    const onClose = openMenu();
    await flushFrame();
    await clickCopy();
    expect(writeText).toHaveBeenCalledWith("src/app/foo.rs");
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(toast.info).toHaveBeenCalledWith("Copied src/app/foo.rs");
    expect(toast.error).not.toHaveBeenCalled();
  });

  it.each([
    [true, "info", "Copied src/app/foo.rs"],
    [false, "error", "Couldn't copy path to clipboard"],
  ] as const)("falls back to execCommand in an insecure context (succeeds=%s)", async (ok, kind, message) => {
    const { execCommand, toast } = stubClipboard(false, ok);
    openMenu();
    await clickCopy();
    expect(execCommand).toHaveBeenCalledWith("copy");
    expect(toast[kind]).toHaveBeenCalledWith(message);
    expect(toast[kind === "info" ? "error" : "info"]).not.toHaveBeenCalled();
  });

  it("opens the file's URL in a new tab", async () => {
    const tab = stubTab();
    const png = new Response("png", { headers: { "Content-Type": "image/png" } });
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(png));
    vi.stubGlobal("URL", { createObjectURL: vi.fn(() => "blob:logo"), revokeObjectURL: vi.fn() });
    const toast = stubToast();
    const onClose = openMenu({ path: "assets/logo.png", open: { url: "/raw/logo.png" } });

    const items = screen.getAllByRole("menuitem").map((b) => b.textContent);
    expect(items).toEqual(["Open file", "Copy relative path"]);
    fireEvent.click(screen.getByText("Open file"));
    // Opened within the click, before the fetch resolves.
    expect(window.open).toHaveBeenCalledWith("about:blank", "_blank");
    expect(onClose).toHaveBeenCalledTimes(1);
    await settle();
    expect(fetch).toHaveBeenCalledWith("/raw/logo.png");
    await vi.waitFor(() => expect(tab.location.href).toBe("blob:logo"));
    expect(toast.error).not.toHaveBeenCalled();
  });

  it("closes the menu open before it, and closes when another one opens", () => {
    const closeOther = vi.fn();
    menuBus.addEventListener("close", closeOther);
    const onClose = openMenu();
    menuBus.removeEventListener("close", closeOther);
    expect(closeOther).toHaveBeenCalledTimes(1);
    expect(onClose).not.toHaveBeenCalled();
    closeOtherContextMenus();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("closes on Escape and keeps the key from the app shortcuts", () => {
    const onClose = openMenu();
    const shortcut = vi.fn();
    document.addEventListener("keydown", shortcut, true);
    fireEvent.keyDown(document.body, { key: "Escape" });
    document.removeEventListener("keydown", shortcut, true);
    fireEvent.keyUp(document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(shortcut).not.toHaveBeenCalled();
  });
});
