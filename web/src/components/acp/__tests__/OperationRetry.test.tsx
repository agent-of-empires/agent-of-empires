// @vitest-environment jsdom

import { ComposerPrimitive } from "@assistant-ui/react";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { clearAcpCache } from "../../../hooks/useAcpSession";
import {
  currentControlSnapshot,
  flushAsync,
  installAcpFakes,
  json,
  lastSocket,
  profileWrapper,
  type Call,
  type Route,
} from "../../../hooks/__tests__/acpHarness";
import type * as AttachmentStore from "../../../lib/attachmentStore";
import { deleteAttachmentsUpTo, listAttachmentSessionIds } from "../../../lib/attachmentStore";
import { getDraft, getDraftAttachments, setDraftAttachments } from "../../../lib/acpDrafts";
import { canSubmitPromptIntent, nativeInputAvailable, type SessionRecovery } from "../../../lib/acpTypes";
import { AcpRuntime, type AcpContext } from "../AcpRuntime";
import { Composer } from "../Composer";

const hydration = vi.hoisted(() => ({
  gate: null as Promise<void> | null,
  entered: null as (() => void) | null,
  finished: null as Promise<unknown> | null,
  release: null as (() => void) | null,
}));
vi.mock("../../../lib/attachmentStore", async (importOriginal) => {
  const real = await importOriginal<typeof AttachmentStore>();
  return {
    ...real,
    loadAttachments: (id: string) => {
      const gate = hydration.gate;
      const read = (async () => {
        const stored = await real.loadAttachments(id);
        hydration.entered?.();
        await gate;
        return stored;
      })();
      hydration.finished = read;
      return read;
    },
  };
});

const recovery: SessionRecovery = {
  reason: "operation_failed",
  diagnostic: "Provider rejected the operation.",
  evidence: null,
  runtime: "acp_transport_ready",
  work_in_progress: false,
  uncertainty: null,
  guidance: "Compose explicit input for the existing Agent.",
  actions: { attach: true, retry_operation: true, restart_same: false, stop: true, fresh: false },
  expected: "original-selection",
  observe_expected: "original-native-runner",
};
const stored = { kind: "image" as const, mimeType: "image/png", dataB64: "b2xk", name: "stored.png" };
let calls: Call[];
let current: AcpContext;
let promptRoute: Route;
const queued = [{ id: "queued-original", seq: 1, text: "server queued input", created_at: "2026-01-01T00:00:00Z" }];
const posts = () => calls.filter((call) => call.method === "POST" && call.url.endsWith("/acp/prompt"));
const queueWrites = () => calls.filter((call) => call.method !== "GET" && call.url.includes("/queue"));

beforeEach(() => {
  localStorage.clear();
  clearAcpCache();
  promptRoute = () => json({ disposition: "sent" }, 202);
  calls = installAcpFakes((call) => {
    if (call.method === "POST" && call.url.endsWith("/acp/prompt")) return promptRoute(call);
    if (call.method === "GET" && call.url.endsWith("/queue")) return json(queued);
    if (call.url === "/api/agents") return json([]);
    if (call.url.endsWith("/files")) return json({ files: [] });
    return undefined;
  });
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent() {
      return false;
    },
  }));
});

afterEach(async () => {
  cleanup();
  hydration.release?.();
  await hydration.finished;
  hydration.release = null;
  hydration.gate = null;
  hydration.entered = null;
  hydration.finished = null;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  clearAcpCache();
  await Promise.all((await listAttachmentSessionIds()).map((id) => deleteAttachmentsUpTo(id, [Infinity, ""])));
  localStorage.clear();
});

async function mount(id: string) {
  const view = render(
    <AcpRuntime sessionId={id}>
      {(ctx) => {
        current = ctx;
        return (
          <>
            <button type="button" onClick={ctx.beginOperationRetry}>
              Retry
            </button>
            {ctx.operationRetryActive && (
              <button type="button" onClick={ctx.cancelOperationRetry}>
                Cancel retry
              </button>
            )}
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
              canForceEndTurn={ctx.canForceEndTurn}
              stopTurn={ctx.stopTurn}
              canSubmit={ctx.status === "open" && canSubmitPromptIntent(ctx.state)}
              turnActive={ctx.state.turnActive}
              enqueuePrompt={ctx.submitComposition}
              queueClearState={ctx.queueClearState}
              resumeAfterClear={ctx.resumeAfterClear}
              promptCapabilities={{ image: true, audio: false, embeddedContext: false }}
              pendingAttachments={ctx.pendingAttachments}
              setPendingAttachments={ctx.setPendingAttachments}
              clearSentAttachments={ctx.clearSentAttachments}
              operationRetryActive={ctx.operationRetryActive}
              compositionControlRef={ctx.compositionControlRef}
              attachmentReadGenerationRef={ctx.attachmentReadGenerationRef}
              queuedPrompts={ctx.state.queuedPrompts}
              editQueuedPrompt={ctx.editQueuedPrompt}
            />
            <ComposerPrimitive.Root>
              <ComposerPrimitive.Send>Submit through runtime</ComposerPrimitive.Send>
            </ComposerPrimitive.Root>
          </>
        );
      }}
    </AcpRuntime>,
    { wrapper: profileWrapper },
  );
  await flushAsync();
  lastSocket().open();
  await flushAsync();
  lastSocket().message(currentControlSnapshot(current.state, { ready: true, recovery }));
  await flushAsync();
  await waitFor(() => expect(current.state.queuedPrompts.map((entry) => entry.id)).toEqual(["queued-original"]));
  return { ...view, textarea: () => view.container.querySelector("textarea")! };
}

function holdFileReads() {
  const reads: { reader: FileReader; file: Blob }[] = [];
  vi.spyOn(FileReader.prototype, "readAsDataURL").mockImplementation(function (this: FileReader, file: Blob) {
    reads.push({ reader: this, file });
  });
  return {
    reads,
    release: async (index: number, data: string) => {
      const { reader } = reads[index]!;
      await act(async () => {
        Object.defineProperty(reader, "result", { configurable: true, value: `data:image/png;base64,${data}` });
        reader.dispatchEvent(new ProgressEvent("load"));
      });
    },
  };
}

function paste(textarea: HTMLTextAreaElement, name: string) {
  const file = new File([name], name, { type: "image/png" });
  fireEvent.paste(textarea, { clipboardData: { items: [{ kind: "file", getAsFile: () => file }] } });
}

it("isolates Retry from already-read stored files and unfinished file encoding, but accepts deliberate new files", async () => {
  const id = "retry-attachment-isolation";
  await setDraftAttachments(id, [stored]);
  const entered = Promise.withResolvers<void>();
  const held = Promise.withResolvers<void>();
  hydration.gate = held.promise;
  hydration.release = held.resolve;
  hydration.entered = entered.resolve;
  const files = holdFileReads();
  const view = await mount(id);
  await entered.promise;
  fireEvent.change(view.textarea(), { target: { value: "old unsent text" } });
  paste(view.textarea(), "old-reading.png");
  expect(files.reads).toHaveLength(1);

  fireEvent.click(view.getByRole("button", { name: "Retry", exact: true }));
  expect(view.textarea().value).toBe("");
  expect(current.pendingAttachments).toEqual([]);
  expect(posts()).toEqual([]);
  paste(view.textarea(), "new.png");
  expect(files.reads).toHaveLength(2);
  await files.release(1, "bmV3");
  await waitFor(() => expect(current.pendingAttachments.map((file) => file.name)).toEqual(["new.png"]));
  await files.release(0, "b2xk");
  await act(async () => {
    hydration.gate = null;
    held.resolve();
    await hydration.finished;
  });
  await flushAsync();
  expect(current.pendingAttachments.map((file) => file.name)).toEqual(["new.png"]);
  expect((await getDraftAttachments(id))?.map((file) => file.name)).toEqual(["new.png"]);

  fireEvent.change(view.textarea(), { target: { value: "new retry input" } });
  fireEvent.keyDown(view.textarea(), { key: "Enter" });
  await waitFor(() => expect(current.operationRetryActive).toBe(false));
  expect(posts()).toHaveLength(1);
  const body = JSON.parse(posts()[0]!.body!);
  expect(body.text).toBe("new retry input");
  expect(body.no_revive).toBe(true);
  expect(body.recovery_expected).toBe("original-native-runner");
  expect(body.attachments).toEqual([{ kind: "image", mime_type: "image/png", name: "new.png", data: "bmV3" }]);
  expect(queueWrites()).toEqual([]);
  expect(await getDraftAttachments(id)).toEqual([]);
});

it("leaves queue recall before Retry and never edits or removes the recalled server entry", async () => {
  const view = await mount("retry-queue-recall");
  fireEvent.change(view.textarea(), { target: { value: "ordinary draft" } });
  view.textarea().setSelectionRange(0, 0);
  fireEvent.keyDown(view.textarea(), { key: "ArrowUp" });
  await waitFor(() => expect(view.textarea().value).toBe("server queued input"));
  fireEvent.click(view.getByRole("button", { name: "Retry", exact: true }));
  expect(view.textarea().value).toBe("");
  fireEvent.keyDown(view.textarea(), { key: "ArrowUp" });
  expect(view.textarea().value).toBe("");
  fireEvent.change(view.textarea(), { target: { value: "explicit retry instead of queue edit" } });
  fireEvent.click(view.getByRole("button", { name: "Send message" }));
  await waitFor(() => expect(current.operationRetryActive).toBe(false));
  expect(posts()).toHaveLength(1);
  expect(JSON.parse(posts()[0]!.body!).text).toBe("explicit retry instead of queue edit");
  expect(queueWrites()).toEqual([]);
  expect(current.state.queuedPrompts.map(({ id, text }) => ({ id, text }))).toEqual([
    { id: "queued-original", text: "server queued input" },
  ]);
  fireEvent.change(view.textarea(), { target: { value: "ordinary input after retry" } });
  fireEvent.keyDown(view.textarea(), { key: "Enter" });
  await waitFor(() => expect(posts()).toHaveLength(2));
  expect(JSON.parse(posts()[1]!.body!).text).toBe("ordinary input after retry");
  expect(queueWrites()).toEqual([]);
});

it.each([
  { revision: "unchanged", editText: false, addFile: false },
  { revision: "new text", editText: true, addFile: false },
  { revision: "new file", editText: false, addFile: true },
  { revision: "new text and file", editText: true, addFile: true },
])("preserves composition custody through held runtime Retry success: $revision", async ({ editText, addFile }) => {
  const response = Promise.withResolvers<Response>();
  const entered = Promise.withResolvers<void>();
  promptRoute = () => {
    entered.resolve();
    return response.promise;
  };
  const files = holdFileReads();
  const id = "retry-runtime-composition-custody";
  const view = await mount(id);
  fireEvent.click(view.getByRole("button", { name: "Retry", exact: true }));
  fireEvent.change(view.textarea(), { target: { value: "submitted runtime retry" } });
  paste(view.textarea(), "submitted.png");
  await files.release(0, "c3VibWl0dGVk");
  await waitFor(() => expect(current.pendingAttachments.map((file) => file.name)).toEqual(["submitted.png"]));
  const restore = vi.spyOn(current.compositionControlRef.current!, "restoreText");

  fireEvent.click(view.getByRole("button", { name: "Submit through runtime" }));
  await entered.promise;
  expect(restore).toHaveBeenCalledWith("submitted runtime retry");
  await waitFor(() => expect(view.textarea().value).toBe("submitted runtime retry"));
  expect(view.textarea().disabled).toBe(false);
  expect(posts()).toHaveLength(1);
  const body = JSON.parse(posts()[0]!.body!);
  expect(body.text).toBe("submitted runtime retry");
  expect(body.no_revive).toBe(true);
  expect(body.recovery_expected).toBe("original-native-runner");
  expect(body.attachments).toEqual([
    { kind: "image", mime_type: "image/png", name: "submitted.png", data: "c3VibWl0dGVk" },
  ]);

  if (editText) {
    fireEvent.change(view.textarea(), { target: { value: "newer runtime draft" } });
    await waitFor(() => expect(view.textarea().value).toBe("newer runtime draft"));
  }
  if (addFile) {
    paste(view.textarea(), "newer.png");
    await files.release(1, "bmV3ZXI=");
    await waitFor(() =>
      expect(current.pendingAttachments.map((file) => file.name)).toEqual(["submitted.png", "newer.png"]),
    );
  }
  const expectedText = editText ? "newer runtime draft" : "submitted runtime retry";
  fireEvent(window, new Event("pagehide"));
  expect(getDraft(id)).toBe(expectedText);

  await act(async () => {
    response.resolve(json({ disposition: "sent" }, 202));
    await response.promise;
  });
  await waitFor(() => expect(current.operationRetryActive).toBe(false));
  await flushAsync();

  const revised = editText || addFile;
  const expectedFiles = revised ? (addFile ? ["submitted.png", "newer.png"] : ["submitted.png"]) : [];
  expect(view.textarea().value).toBe(revised ? expectedText : "");
  expect(getDraft(id)).toBe(revised ? expectedText : "");
  expect(current.pendingAttachments.map((file) => file.name)).toEqual(expectedFiles);
  expect((await getDraftAttachments(id))?.map((file) => file.name)).toEqual(expectedFiles);
  expect(posts()).toHaveLength(1);
  expect(queueWrites()).toEqual([]);
});

it.each(["transport loss", "unconfirmed response"])(
  "labels uncertain Retry delivery after %s and consumes the submitted draft without replay",
  async (failure) => {
    promptRoute = () =>
      failure === "transport loss"
        ? Promise.reject(new TypeError("response lost"))
        : json({ code: "prompt_delivery_unconfirmed" }, 503);
    const view = await mount("retry-delivery-uncertain");
    fireEvent.click(view.getByRole("button", { name: "Retry", exact: true }));
    fireEvent.change(view.textarea(), { target: { value: "might have arrived" } });
    fireEvent.keyDown(view.textarea(), { key: "Enter" });

    await waitFor(() => expect(view.textarea().value).toBe(""));
    expect(current.operationRetryActive).toBe(false);
    expect(posts()).toHaveLength(1);
    const { prompt_id: promptId } = JSON.parse(posts()[0]!.body!);
    expect(current.state.optimisticRows).toContainEqual(
      expect.objectContaining({
        id: promptId,
        text: "might have arrived",
        unconfirmed: true,
        unconfirmedMessage: expect.stringContaining("Inspect the conversation"),
      }),
    );

    fireEvent.keyDown(view.textarea(), { key: "Enter" });
    await flushAsync();
    expect(posts()).toHaveLength(1);
    expect(queueWrites()).toEqual([]);
  },
);

it.each([
  { status: 503, detail: "worker_not_ready: existing Agent unavailable" },
  { status: 409, detail: "recovery_retry_refused: selected recovery changed" },
])("retains a refused Retry ($status) until explicit cancel without replay", async ({ status, detail }) => {
  const response = Promise.withResolvers<Response>();
  promptRoute = () => response.promise;
  const files = holdFileReads();
  const id = "retry-refusal-cancel";
  const view = await mount(id);
  fireEvent.click(view.getByRole("button", { name: "Retry", exact: true }));
  fireEvent.change(view.textarea(), { target: { value: "keep this refused retry" } });
  paste(view.textarea(), "retry.png");
  await files.release(0, "cmV0cnk=");
  fireEvent.click(view.getByRole("button", { name: "Send message" }));
  await waitFor(() => expect(posts()).toHaveLength(1));
  expect(view.textarea().value).toBe("keep this refused retry");
  expect(current.pendingAttachments.map((file) => file.name)).toEqual(["retry.png"]);
  await act(async () => {
    response.resolve(new Response(detail, { status }));
    await response.promise;
  });
  await waitFor(() => expect(current.state.interactionError).not.toBeNull());
  expect(view.textarea().value).toBe("keep this refused retry");
  expect(current.state.optimisticRows.some((row) => row.id === JSON.parse(posts()[0]!.body!).prompt_id)).toBe(false);
  expect(current.pendingAttachments.map((file) => file.name)).toEqual(["retry.png"]);
  fireEvent(window, new Event("pagehide"));
  expect(getDraft(id)).toBe("keep this refused retry");
  expect((await getDraftAttachments(id))?.map((file) => file.name)).toEqual(["retry.png"]);

  lastSocket().message(currentControlSnapshot(current.state, { ready: true, recovery: null }));
  await flushAsync();
  fireEvent.keyDown(view.textarea(), { key: "Enter" });
  await flushAsync();
  expect(posts()).toHaveLength(1);
  expect(current.operationRetryActive).toBe(true);
  expect(view.textarea().value).toBe("keep this refused retry");
  expect(current.pendingAttachments.map((file) => file.name)).toEqual(["retry.png"]);
  expect(queueWrites()).toEqual([]);
  expect(calls.filter((call) => call.method === "PATCH" && call.url.endsWith("/snooze"))).toEqual([]);

  paste(view.textarea(), "cancelled-read.png");
  fireEvent.click(view.getByRole("button", { name: "Cancel retry" }));
  await files.release(1, "Y2FuY2VsbGVk");
  expect(current.operationRetryActive).toBe(false);
  expect(view.textarea().value).toBe("");
  expect(current.pendingAttachments).toEqual([]);
  expect(getDraft(id)).toBe("");
  expect(await getDraftAttachments(id)).toEqual([]);
  expect(posts()).toHaveLength(1);
  expect(queueWrites()).toEqual([]);

  promptRoute = () => json({ disposition: "sent" }, 202);
  fireEvent.change(view.textarea(), { target: { value: "ordinary new input" } });
  fireEvent.keyDown(view.textarea(), { key: "Enter" });
  await waitFor(() => expect(posts()).toHaveLength(2));
  expect(JSON.parse(posts()[1]!.body!).text).toBe("ordinary new input");
  expect(JSON.parse(posts()[1]!.body!).attachments ?? []).toEqual([]);
  expect(queueWrites()).toEqual([]);
});
