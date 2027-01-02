// @vitest-environment jsdom

import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import {
  currentControlSnapshot,
  flushAsync,
  installAcpFakes,
  json,
  lastSocket,
  profileWrapper,
} from "../../../hooks/__tests__/acpHarness";
import { clearAcpCache } from "../../../hooks/useAcpSession";
import { nativeInputAvailable } from "../../../lib/acpTypes";
import { getDraft } from "../../../lib/acpDrafts";
import { AcpRuntime, type AcpContext } from "../AcpRuntime";
import { Composer } from "../Composer";
import { composerAcceptingRestore } from "../composerField";

const EDIT = `second${" edited".repeat(100)}`;
let first: PromiseWithResolvers<Response>;
let current: AcpContext;

beforeEach(() => {
  localStorage.clear();
  clearAcpCache();
  first = Promise.withResolvers();
  installAcpFakes(({ method, url, body }) => {
    if (method === "POST" && url.endsWith("/acp/prompt"))
      return body?.includes("first") ? first.promise : new Response("rate limited", { status: 429 });
    return url === "/api/agents" ? json([]) : undefined;
  });
  const query = { matches: false, addEventListener() {}, removeEventListener() {} };
  vi.stubGlobal("matchMedia", () => query);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  clearAcpCache();
  localStorage.clear();
});

function mount(id: string) {
  return render(
    <AcpRuntime sessionId={id}>
      {(ctx) => {
        current = ctx;
        return (
          <Composer
            sessionId={id}
            currentAgent={ctx.state.agent}
            currentProvider={null}
            availableModes={ctx.state.availableModes}
            currentModeId={ctx.state.currentModeId}
            legacyMode={ctx.state.mode}
            configOptions={ctx.state.configOptions}
            pendingConfigOption={ctx.state.pendingConfigOption}
            setConfigOption={ctx.setConfigOption}
            sessionUsage={ctx.state.sessionUsage}
            authStatus={ctx.state.authStatus}
            availableCommands={ctx.state.availableCommands}
            connected={ctx.status === "open" && nativeInputAvailable(ctx.state)}
            canCancelHostIntent={false}
            canForceEndTurn={ctx.canForceEndTurn}
            stopTurn={ctx.stopTurn}
            canSubmit={ctx.canSendQueuedNow}
            turnActive={ctx.state.turnActive}
            enqueuePrompt={ctx.sendPrompt}
            queueClearState={ctx.queueClearState}
            resumeAfterClear={ctx.resumeAfterClear}
            promptCapabilities={ctx.state.promptCapabilities}
            pendingAttachments={ctx.pendingAttachments}
            composerFieldRef={ctx.composerFieldRef}
            setPendingAttachments={ctx.setPendingAttachments}
            clearSentAttachments={ctx.clearSentAttachments}
            queuedPrompts={ctx.state.queuedPrompts}
            editQueuedPrompt={ctx.editQueuedPrompt}
          />
        );
      }}
    </AcpRuntime>,
    { wrapper: profileWrapper },
  );
}

// The text stored before the edit goes only once the edit is the stored draft.
it.each([
  { storage: "has room", draft: EDIT, kept: [] },
  { storage: "is full", draft: "", kept: ["second"] },
])("a refused prompt goes back in the box, and a reload still has it when storage $storage", async (at) => {
  const id = `refused-${at.kept.length}`;
  const view = mount(id);
  await flushAsync();
  lastSocket().open();
  await flushAsync();
  lastSocket().message(currentControlSnapshot(current.state, { ready: true }));
  await flushAsync();
  // The box takes text back only once its stored files have loaded.
  await waitFor(() => expect(composerAcceptingRestore(id, "second")).toBeDefined());
  act(() => void current.sendPrompt("first"));
  act(() => void current.sendPrompt("second"));
  await waitFor(() => expect(current.state.queuedPrompts).toMatchObject([{ text: "second", pending: true }]));

  if (at.kept.length > 0) {
    // No saved transcript is left to evict, and nothing longer than what is stored fits.
    for (const key of Object.keys(localStorage)) if (key.startsWith("aoe:acp-state:")) localStorage.removeItem(key);
    const used = () => Object.entries(localStorage).reduce((sum, [k, v]) => sum + k.length + v.length, 0);
    const limit = used();
    const { setItem } = Storage.prototype;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key, value) {
      const old = this.getItem(key);
      const freed = old === null ? 0 : key.length + old.length;
      if (used() - freed + key.length + value.length > limit) throw new DOMException("full", "QuotaExceededError");
      setItem.call(this, key, value);
    });
  }
  await act(async () => void (await current.editQueuedPrompt(current.state.queuedPrompts[0]!.id, EDIT)));
  await act(async () => first.resolve(json({ disposition: "sent" }, 202)));
  await waitFor(() => expect(view.container.querySelector("textarea")!.value).toBe(EDIT));

  expect(getDraft(id)).toBe(at.draft);
  const shown = () => current.state.optimisticRows.filter((row) => row.notSent).map((row) => row.text);
  expect(shown()).toEqual(at.kept.length > 0 ? [EDIT] : []);
  // Also after the box's own delayed save.
  view.unmount();
  expect(getDraft(id)).toBe(at.draft);
  vi.resetModules();
  const reloaded = (await import("../../../hooks/acpSession/stateCache")).loadPersistedState(id);
  expect(reloaded?.optimisticRows.filter((row) => row.notSent).map((row) => row.text) ?? []).toEqual(at.kept);
});
