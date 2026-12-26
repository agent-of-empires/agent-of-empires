// Sits between an agent and one stdio MCP server and holds back switched-off tools.
// Usage: node filter.mjs <policy json> <command> [args...]
// The policy is {"read": bool, "write": bool, "tools": {name: [if read-only, otherwise]}}.
// Stdout carries only JSON-RPC lines.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import readline from "node:readline";

const [rawPolicy, command, ...args] = process.argv.slice(2);
const policy = JSON.parse(rawPolicy);
const OWN_ID = `aoe-tool-filter-${randomUUID()}-`;
const LIST_PAGES = 20;
const LIST_TIMEOUT_MS = 30_000;
const META = "_meta";
const OFF_TEXT = "This tool is switched off by an MCP tool setting.";

// Tool name to its readOnlyHint, from every list the server has sent.
const hints = new Map();
const own = new Map();
let asked = 0;

const child = spawn(command, args, { stdio: ["pipe", "pipe", "inherit"] });
child.on("error", () => process.exit(127));
child.on("exit", (code) => process.stdout.write("", () => process.exit(code ?? 1)));
child.stdin.on("error", () => {});
process.stdout.on("error", () => process.exit(0));

const toAgent = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
const toServer = (message) => child.stdin.write(`${JSON.stringify(message)}\n`);

const classes = (tool) => (Object.hasOwn(policy.tools, tool) ? policy.tools[tool] : [policy.read, policy.write]);
const allows = (tool, readOnly) => classes(tool)[readOnly === true ? 0 : 1];

function learn(tools) {
  for (const tool of tools) {
    if (typeof tool?.name === "string") {
      hints.set(tool.name, tool.annotations?.readOnlyHint === true);
    }
  }
}

function askPage(params) {
  asked += 1;
  const id = `${OWN_ID}${asked}`;
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      own.delete(id);
      resolve(undefined);
    }, LIST_TIMEOUT_MS);
    own.set(id, (result) => {
      clearTimeout(timer);
      resolve(result);
    });
    toServer({ jsonrpc: "2.0", id, method: "tools/list", params });
  });
}

async function classify(tool, meta) {
  let cursor;
  for (let page = 0; page < LIST_PAGES && !hints.has(tool); page += 1) {
    const result = await askPage({ ...(meta && { [META]: meta }), ...(cursor && { cursor }) });
    cursor = result?.nextCursor;
    if (!cursor) {
      break;
    }
  }
  return hints.get(tool);
}

async function call(message) {
  const tool = message.params?.name;
  let allowed = false;
  if (typeof tool === "string") {
    const [read, write] = classes(tool);
    if (read === write) {
      allowed = read;
    } else {
      const readOnly = hints.get(tool) ?? (await classify(tool, message.params[META]));
      allowed = readOnly !== undefined && allows(tool, readOnly);
    }
  }
  if (allowed) {
    toServer(message);
  } else if (message.id !== undefined) {
    toAgent({
      jsonrpc: "2.0",
      id: message.id,
      result: { resultType: "complete", isError: true, content: [{ type: "text", text: OFF_TEXT }] },
    });
  }
}

function parsed(line, reviver) {
  try {
    const message = JSON.parse(line, reviver);
    // One message per line; MCP has no batches since 2025-06-18.
    return message !== null && typeof message === "object" && !Array.isArray(message) ? message : undefined;
  } catch {
    return undefined;
  }
}

readline.createInterface({ input: process.stdin, crlfDelay: Infinity }).on("line", (line) => {
  if (line.trim().length === 0) {
    return;
  }
  // The server gets the message as checked, so one that would not survive that is refused.
  let lossy = false;
  const message = parsed(line, (_, value) => {
    lossy ||= Number.isInteger(value) && !Number.isSafeInteger(value);
    return value;
  });
  if (message === undefined || lossy) {
    const reason = lossy ? "A number is too large to pass the MCP tool filter" : "Invalid Request";
    toAgent({ jsonrpc: "2.0", id: message?.id ?? null, error: { code: -32600, message: reason } });
  } else if (message.method === "tools/call") {
    void call(message);
  } else {
    toServer(message);
  }
}).on("close", () => child.stdin.end());

readline.createInterface({ input: child.stdout, crlfDelay: Infinity }).on("line", (line) => {
  const message = parsed(line);
  if (message === undefined) {
    return;
  }
  if (message.method === "notifications/tools/list_changed") {
    hints.clear();
  }
  const tools = message.result?.tools;
  if (Array.isArray(tools)) {
    learn(tools);
  }
  if (message.method === undefined && own.has(message.id)) {
    own.get(message.id)(message.result);
    own.delete(message.id);
    return;
  }
  if (Array.isArray(tools)) {
    message.result.tools = tools.filter((tool) => allows(tool?.name, tool?.annotations?.readOnlyHint));
    toAgent(message);
  } else {
    process.stdout.write(`${line}\n`);
  }
});
