import { describe, expect, it } from "vitest";

import { messageActionRows, type MenuMessage } from "./messageActions";

const prompt = { role: "user", card: false, label: null, canSend: true } as const;

describe("messageActionRows", () => {
  it.each<[string, MenuMessage, string[]]>([
    ["a prompt", prompt, ["copy", "edit", "resend", "select"]],
    ["a prompt being sent again", { ...prompt, resending: true }, ["copy", "edit", "select"]],
    ["a prompt still being sent", { ...prompt, sending: true }, ["copy", "select"]],
    ["a card", { ...prompt, card: true }, ["copy", "select"]],
    ["a Not sent prompt", { ...prompt, label: "notSent" }, ["copy", "putBack", "select"]],
    ["a prompt whose outcome isn't known", { ...prompt, label: "unconfirmed" }, ["copy", "select"]],
    ["a prompt in a read-only Session", { ...prompt, canSend: false }, ["copy", "select"]],
    ["an agent message", { role: "assistant" }, ["copy", "copyMarkdown", "select"]],
  ])("offers %s its rows", (_name, message, rows) => {
    expect(messageActionRows(message)).toEqual(rows);
  });
});
