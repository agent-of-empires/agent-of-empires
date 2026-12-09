// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { AgentProfileProvider } from "../../../lib/agentProfileContext";
import { McpToolCard } from "../NamedToolCards";
import { makeCompletion, makeToolCall } from "../__fixtures__/toolCalls";

afterEach(cleanup);

const card = (server: string, args: object, result?: object) => (
  <AgentProfileProvider profile={null}>
    <McpToolCard
      tool={makeToolCall({ name: `mcp__${server}__send`, args_preview: JSON.stringify(args) })}
      result={result ? makeCompletion({ text: JSON.stringify(result) }) : undefined}
      server={server}
      verb="send"
    />
  </AgentProfileProvider>
);

describe("McpToolCard for the aoe server", () => {
  it("links the sessions a call names in its arguments and its result", () => {
    render(card("aoe", { session_id: "76fe33cbeb82417e", message: "hi" }, { id: "0123456789abcdef" }));
    const links = screen.getByTestId("aoe-tool-session-links").querySelectorAll("a");
    expect([...links].map((a) => a.getAttribute("href"))).toEqual([
      "/session/76fe33cbeb82417e",
      "/session/0123456789abcdef",
    ]);
  });

  it("adds no links for another server or when no session is named", () => {
    const { unmount } = render(card("github", { session_id: "76fe33cbeb82417e" }));
    expect(screen.queryByTestId("aoe-tool-session-links")).toBeNull();
    unmount();
    render(card("aoe", { message: "hi" }));
    expect(screen.queryByTestId("aoe-tool-session-links")).toBeNull();
  });
});
