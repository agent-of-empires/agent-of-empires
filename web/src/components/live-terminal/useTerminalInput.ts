import { useCallback, useEffect, useLayoutEffect, useRef, type RefObject } from "react";
import {
  bindHiddenInput,
  invalidateRetainedImeContext,
  registerMobileKeyboardProxyReceiver,
  resetHiddenInput,
  type MobileKeyboardProxyInput,
} from "../../lib/mobileKeyboardProxy";
import { writeClipboard } from "../../lib/clipboard";
import { IS_MAC } from "../../lib/shortcuts";
import {
  altPrintableMetaKey,
  controlCode,
  escapePastePath,
  specialKeySequence,
  type KeyboardLayoutReader,
} from "./keySequences";
import type { TypedLineEvent } from "../../lib/typedLine";

const textareaOf = (e: Event) => (e.target instanceof HTMLTextAreaElement ? e.target : null);

/** Keyboard, IME, and paste handling for the hidden terminal input and App's persistent keyboard proxy. */
export function useTerminalInput({
  active,
  inputRef,
  ctrlActiveRef,
  clearCtrl,
  sendData,
  sendPaste,
  uploadPastedImage,
  captureWriteAdmission,
  onTabEscape,
  onSubmit,
  onTyped,
  onProxyFocusChange,
  bindKeyboardProxy = true,
}: {
  active: boolean;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  ctrlActiveRef: RefObject<boolean>;
  clearCtrl: () => void;
  sendData: (data: string) => boolean;
  /** Pastes through tmux, which adds bracketed-paste markers only when the pane enabled them. */
  sendPaste: (text: string, submit: boolean) => boolean;
  uploadPastedImage: (file: File, canWrite: () => boolean) => Promise<string | null>;
  captureWriteAdmission: () => () => boolean;
  /** Takes a plain Tab instead of the pane when it returns true. */
  onTabEscape?: () => boolean;
  /** Runs after a plain Enter reaches the pane; Shift+Enter and other chords are not submits. */
  onSubmit?: () => void;
  /** What the pane received, for the typing bar's copy of the line; a refused send reports nothing. */
  onTyped?: (event: TypedLineEvent) => void;
  /** App's keyboard proxy gained or lost focus while this terminal receives its input. */
  onProxyFocusChange?: (focused: boolean) => void;
  /** Whether App's keyboard proxy types into this terminal; off when another field takes it. */
  bindKeyboardProxy?: boolean;
}) {
  const composingRef = useRef(false);
  const activeRef = useRef(active);
  const onTabEscapeRef = useRef(onTabEscape);
  const onSubmitRef = useRef(onSubmit);
  const onTypedRef = useRef(onTyped);
  const onProxyFocusChangeRef = useRef(onProxyFocusChange);
  useLayoutEffect(() => {
    activeRef.current = active;
    onTabEscapeRef.current = onTabEscape;
    onSubmitRef.current = onSubmit;
    onTypedRef.current = onTyped;
    onProxyFocusChangeRef.current = onProxyFocusChange;
  }, [active, onTabEscape, onSubmit, onTyped, onProxyFocusChange]);
  const typed = useCallback((event: TypedLineEvent) => onTypedRef.current?.(event), []);
  const clearTyped = useCallback((sent: boolean) => sent && onTypedRef.current?.({ type: "clear" }), []);

  const keyboardLayoutRef = useRef<KeyboardLayoutReader | null>(null);
  useEffect(() => {
    const keyboard = (navigator as Navigator & { keyboard?: { getLayoutMap?: () => Promise<KeyboardLayoutReader> } })
      .keyboard;
    let cancelled = false;
    keyboard
      ?.getLayoutMap?.()
      .then((layoutMap) => {
        if (!cancelled) keyboardLayoutRef.current = layoutMap;
      })
      // Firefox and Safari have no layout map; the physical-key fallback applies.
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  /** Whether `data` itself reached the pane, or a virtual-Ctrl chord sent a control code instead. */
  const sendKeys = useCallback(
    (data: string): "sent" | "ctrl" | "refused" => {
      const ctrl = ctrlActiveRef.current ? controlCode(data) : null;
      if (ctrl == null) return sendData(data) ? "sent" : "refused";
      // A refused chord sent nothing, so Ctrl stays latched and the line is unchanged.
      if (!sendData(ctrl)) return "refused";
      clearCtrl();
      return "ctrl";
    },
    [sendData, ctrlActiveRef, clearCtrl],
  );

  // The return value tells the hidden textarea whether it may keep the edit.
  const handleProxyInput = useCallback(
    (input: MobileKeyboardProxyInput): boolean => {
      switch (input.inputType) {
        case "edit": {
          const result = sendKeys("\x7f".repeat(input.deleted) + input.data);
          if (result === "sent") typed({ type: "edit", deleted: input.deleted, data: input.data });
          else clearTyped(result === "ctrl");
          return result === "sent";
        }
        case "insertLineBreak":
        case "insertParagraph": {
          const result = sendKeys("\r");
          clearTyped(result !== "refused");
          if (result === "sent") onSubmitRef.current?.();
          return result === "sent";
        }
        case "insertFromPaste":
          // The paste bypasses the textarea, so the retained IME syllable no longer mirrors the line.
          invalidateRetainedImeContext(inputRef.current);
          if (input.data && sendPaste(input.data, false)) typed({ type: "paste", text: input.data });
          return true;
      }
    },
    [sendKeys, sendPaste, inputRef, typed, clearTyped],
  );

  useEffect(() => {
    const ta = inputRef.current;
    if (!ta) return;
    return bindHiddenInput(ta, handleProxyInput, "live");
  }, [handleProxyInput, inputRef]);

  const onKeyDown = useCallback(
    (e: KeyboardEvent) => {
      if (composingRef.current || e.isComposing) return;
      // A plain Backspace edits the textarea natively, so autorepeat and word deletes reach the pane as a diff.
      if (e.key === "Backspace" && !e.altKey && !e.ctrlKey && !e.metaKey) return;
      const plain = !e.shiftKey && !e.altKey && !e.ctrlKey && !e.metaKey;
      if (e.key === "Tab" && plain && onTabEscapeRef.current?.()) {
        e.preventDefault();
        return;
      }
      const seq = specialKeySequence(e);
      if (seq) {
        e.preventDefault();
        // Enter submits and other special keys rewrite the line, so the IME shadow is stale either way.
        invalidateRetainedImeContext(textareaOf(e));
        const sent = sendData(seq);
        clearTyped(sent);
        if (sent && e.key === "Enter" && plain) onSubmitRef.current?.();
        return;
      }
      // Ctrl+Shift+C copies the rendered selection; the focused textarea has nothing to copy.
      if (e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && e.key.toLowerCase() === "c") {
        e.preventDefault();
        const text = window.getSelection()?.toString() ?? "";
        if (text) void writeClipboard(text);
        return;
      }
      // Hardware Ctrl+letter chords, except Ctrl+V, which stays the native paste.
      const ctrl = e.ctrlKey && !e.metaKey && !e.altKey && e.key.toLowerCase() !== "v" ? controlCode(e.key) : null;
      if (ctrl) {
        e.preventDefault();
        invalidateRetainedImeContext(textareaOf(e));
        clearTyped(sendData(ctrl));
      }
    },
    [sendData, clearTyped],
  );

  // Capture phase, so printable Alt chords beat browser accelerators such as Alt+V.
  const onKeyDownCapture = useCallback(
    (e: KeyboardEvent) => {
      if (composingRef.current || e.isComposing || !e.altKey || e.ctrlKey || e.metaKey) return;
      const metaKey = altPrintableMetaKey(e, keyboardLayoutRef.current, IS_MAC);
      if (!metaKey) return;
      e.preventDefault();
      e.stopPropagation();
      invalidateRetainedImeContext(textareaOf(e));
      clearTyped(sendData(`\x1b${metaKey}`));
    },
    [sendData, clearTyped],
  );

  const onPaste = useCallback(
    (e: ClipboardEvent) => {
      const canWrite = captureWriteAdmission();
      if (!canWrite()) {
        e.preventDefault();
        return;
      }
      // clipboardData may not survive an await, so read it synchronously.
      const text = e.clipboardData?.getData("text/plain") ?? "";
      const imageFiles = Array.from(e.clipboardData?.items ?? [])
        .filter((it) => it.kind === "file")
        .map((it) => it.getAsFile())
        .filter((f): f is File => f != null && f.type.startsWith("image/"));
      e.preventDefault();
      invalidateRetainedImeContext(textareaOf(e));
      if (imageFiles.length === 0) {
        if (text && sendPaste(text, false)) typed({ type: "paste", text });
        return;
      }
      // Images cannot be typed into the pane: upload them and paste the paths the agent can read.
      void (async () => {
        const paths = (await Promise.all(imageFiles.map((f) => uploadPastedImage(f, canWrite)))).filter(
          (p): p is string => p != null,
        );
        const parts = [text.trim(), ...paths.map(escapePastePath)].filter((s) => s.length > 0);
        const target = inputRef.current;
        if (!canWrite() || parts.length === 0 || !target) return;
        // A background session may finish its paste but must not invalidate the foreground proxy.
        if (activeRef.current) invalidateRetainedImeContext(target);
        else resetHiddenInput(target);
        const pasted = ` ${parts.join(" ")} `;
        if (sendPaste(pasted, false)) typed({ type: "paste", text: pasted });
      })();
    },
    [inputRef, sendPaste, uploadPastedImage, captureWriteAdmission, typed],
  );

  // Composition text is sent by the hidden input's diff at compositionend; this only gates key handling.
  const onCompositionStart = useCallback(() => {
    composingRef.current = true;
  }, []);
  const onCompositionUpdate = useCallback((e: CompositionEvent) => typed({ type: "composing", text: e.data }), [typed]);
  const onCompositionEnd = useCallback(() => {
    composingRef.current = false;
    // A committed composition arrives as an edit; a cancelled one leaves nothing.
    typed({ type: "composing", text: "" });
  }, [typed]);

  // App's persistent keyboard proxy keeps focus after a session tap on iOS, so its native events are handled directly.
  useEffect(() => {
    if (!active || !bindKeyboardProxy) return;
    const proxy = document.querySelector<HTMLTextAreaElement>("[data-keyboard-proxy]");
    if (!proxy) return;
    // Before the receiver takes queued edits: reporting focus clears the bar, which must not drop them.
    if (document.activeElement === proxy) onProxyFocusChangeRef.current?.(true);
    const unregister = registerMobileKeyboardProxyReceiver(handleProxyInput);
    const focusChanged = (focused: boolean) => () => onProxyFocusChangeRef.current?.(focused);
    const listeners: [string, EventListener, boolean?][] = [
      ["focus", focusChanged(true)],
      ["blur", focusChanged(false)],
      ["keydown", onKeyDownCapture as EventListener, true],
      ["keydown", onKeyDown as EventListener],
      ["paste", onPaste as EventListener],
      ["compositionstart", onCompositionStart],
      ["compositionupdate", onCompositionUpdate as EventListener],
      ["compositionend", onCompositionEnd],
    ];
    for (const [type, fn, capture] of listeners) proxy.addEventListener(type, fn, capture);
    return () => {
      onProxyFocusChangeRef.current?.(false);
      unregister();
      for (const [type, fn, capture] of listeners) proxy.removeEventListener(type, fn, capture);
    };
  }, [
    active,
    bindKeyboardProxy,
    onKeyDownCapture,
    onKeyDown,
    handleProxyInput,
    onPaste,
    onCompositionStart,
    onCompositionUpdate,
    onCompositionEnd,
  ]);

  return { onKeyDown, onKeyDownCapture, onPaste, onCompositionStart, onCompositionUpdate, onCompositionEnd };
}
