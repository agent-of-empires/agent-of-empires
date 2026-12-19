import { createInterface } from "node:readline";

// Minimal stdio MCP server for tests: one echo tool plus server instructions.
const lines = createInterface({ input: process.stdin });

function send(message) {
  process.stdout.write(`${JSON.stringify(message)}\n`);
}

lines.on("line", (line) => {
  if (!line.trim()) return;
  const message = JSON.parse(line);
  if (message.id === undefined) return;
  const reply = (result) =>
    send({ jsonrpc: "2.0", id: message.id, result });
  switch (message.method) {
    case "initialize":
      reply({
        protocolVersion: message.params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "echo", version: "0.0.1" },
        instructions: "Use the echo tool for tests.",
      });
      break;
    case "tools/list":
      reply({
        tools: [
          {
            name: "echo",
            description: "Echo text",
            inputSchema: {
              type: "object",
              properties: { text: { type: "string" } },
              required: ["text"],
            },
          },
        ],
      });
      break;
    case "tools/call": {
      const text = String(message.params?.arguments?.text ?? "");
      if (text === "fail") {
        reply({
          isError: true,
          content: [{ type: "text", text: "echo failed" }],
        });
      } else {
        reply({ content: [{ type: "text", text: `${text}!` }] });
      }
      break;
    }
    case "ping":
      reply({});
      break;
    default:
      send({
        jsonrpc: "2.0",
        id: message.id,
        error: { code: -32601, message: "method not found" },
      });
  }
});
