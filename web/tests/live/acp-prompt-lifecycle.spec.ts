// Structured view over REST: a denied permission request and the context primer.

import { test, expect } from "../helpers/liveTest";
import {
  chunk,
  endTurn,
  postAcp,
  postPrompt,
  replayFrames,
  script,
  seedAcpSession,
  startAcpSession,
} from "../helpers/acp";

const expect2xx = (res: Response) => {
  expect(res.status).toBeGreaterThanOrEqual(200);
  expect(res.status).toBeLessThan(300);
};

type ApprovalFrame = {
  event?: {
    ApprovalRequested?: { approval?: { nonce?: string } };
    ToolCallCompleted?: { tool_call_id?: string; is_error?: boolean };
  };
};

/** Prompt a turn that requests permission and return the server-generated approval nonce. */
async function requestApproval(spawnServe: Parameters<typeof startAcpSession>[0], title: string) {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title,
    fakeAcpScript: script(
      endTurn(chunk("Considering write..."), {
        sessionUpdate: "permission_request",
        toolCall: { toolCallId: "fake-tool-call-1", title: "Write file", kind: "edit" },
      }),
    ),
  });
  await postPrompt(serve.baseUrl, sessionId, "write a file");
  const frames = async () => (await replayFrames(serve.baseUrl, sessionId)) as ApprovalFrame[];
  const nonceOf = async () => (await frames()).find((f) => f.event?.ApprovalRequested?.approval?.nonce);
  await expect.poll(nonceOf, { timeout: 15_000, intervals: [100, 200, 500, 1000] }).toBeDefined();
  const nonce = (await nonceOf())!.event!.ApprovalRequested!.approval!.nonce!;
  const resolve = (decision: "Allow" | "Deny") =>
    // ApprovalDecisionWire is PascalCase; "allow" is a 422.
    postAcp(serve.baseUrl, sessionId, `/approvals/${nonce}`, { decision });
  return { frames, resolve };
}

test("denied permission closes the tool card with an error completion (#1713)", async ({ spawnServe }) => {
  const { frames, resolve } = await requestApproval(spawnServe, "acp-approval-deny");
  expect2xx(await resolve("Deny"));
  // The denied tool never runs, so its started card must get a terminal error completion.
  await expect
    .poll(
      async () =>
        (await frames()).some(
          (f) =>
            f.event?.ToolCallCompleted?.tool_call_id === "fake-tool-call-1" &&
            f.event?.ToolCallCompleted?.is_error === true,
        ),
      { timeout: 15_000, intervals: [100, 200, 500, 1000] },
    )
    .toBe(true);
});

// force_end_turn and user prompts are published straight to the event store, so this needs no live worker.
// Replay paging is pinned by Rust event_store::replay tests (forward_pages_reassemble_the_full_replay).
test.describe("event store", () => {
  test("structured view/context-primer renders the seeded turn", async ({ spawnServe }) => {
    const primerText = "primer-fixture-prompt-1224";
    const { serve, sessionId } = await seedAcpSession(spawnServe, { title: "acp-primer" });
    await postAcp(serve.baseUrl, sessionId, "/enable");
    await postPrompt(serve.baseUrl, sessionId, primerText);
    // The synthetic Stopped closes the turn so the primer renders it complete.
    await postAcp(serve.baseUrl, sessionId, "/force_end_turn");

    let highestSeq = 0;
    await expect
      .poll(
        async () => {
          const replay = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp/replay?since=0`).then((r) =>
            r.json(),
          );
          const json = JSON.stringify(replay.frames);
          if (!json.includes(primerText) || !json.includes("user_forced") || replay.highest_seq === null) return false;
          highestSeq = replay.highest_seq;
          return true;
        },
        { timeout: 15_000, intervals: [100, 200, 500, 1000] },
      )
      .toBe(true);
    expect(highestSeq).toBeGreaterThan(0);

    const primerRes = await fetch(
      `${serve.baseUrl}/api/sessions/${sessionId}/acp/context-primer?before_seq=${highestSeq + 1}`,
    );
    expect(primerRes.ok).toBeTruthy();
    const primer = (await primerRes.json()) as {
      primer: string;
      included_event_count: number;
      included_turn_count: number;
      max_chars: number;
    };
    expect(primer.included_event_count).toBeGreaterThan(0);
    expect(primer.included_turn_count).toBeGreaterThanOrEqual(1);
    expect(primer.primer).toContain(primerText);
    expect(primer.max_chars).toBeGreaterThan(0);
  });
});
