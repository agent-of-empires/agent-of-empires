// The startup line of a new Structured view Session, and a running Session that must not show it.

import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

async function openStarting(page: import("@playwright/test").Page) {
  const mock = await mockAcpSession(page, { title: "story-starting", workerStarting: true });
  await openStructuredSession(page, mock);
  const line = page.getByTestId("startup-wait-line");
  await expect(line).toContainText("Starting Fake Agent… You can type now.");
  return line;
}

test("one startup line names the Agent and counts", async ({ page }) => {
  const line = await openStarting(page);
  await expect(page.getByTestId("startup-wait-line")).toHaveCount(1);
  await expect(page.getByText(/structured view worker|few seconds/)).toHaveCount(0);
  await expect(line.getByTestId("startup-wait-elapsed")).toHaveText(/^0:0[0-9]$/);
});

test("a running Session assigned only before the replay tail shows no startup line and keeps Stop and run", async ({
  page,
}) => {
  // Over 1,000 frames, so the assignment reaches the browser only through the seq-0 handshake prefix.
  const turns = Array.from({ length: 400 }, (_, i) => [
    { UserPromptSent: { text: `earlier ${i}`, prompt_id: `p${i}` } },
    agentMessageChunk(`reply ${i}`),
    stopped(),
  ]).flat();
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-assigned-before-tail",
    workerState: "running",
    unassigned: true,
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-after-new" } },
      { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: true } },
      ...turns,
      { UserPromptSent: { text: "Refactor the parser" } },
    ],
  });
  const at = new Date().toISOString();
  await page.route("**/api/sessions/*/queue", (r) =>
    r.fulfill({ json: [{ id: "q1", seq: 1, text: "/compact keep the parser notes", created_at: at }] }),
  );
  const prefix = page.waitForResponse((r) => {
    const url = new URL(r.url());
    return url.pathname.endsWith("/acp/replay") && url.searchParams.get("since") === "0";
  });
  await openStructuredSession(page, mock);
  await prefix;
  await expect(page.getByText("Refactor the parser")).toBeVisible();
  await expect(page.getByTestId("queued-send-now")).toHaveText("Stop and run");
  await expect(page.getByTestId("startup-wait-line")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Restart" })).toHaveCount(0);
});
