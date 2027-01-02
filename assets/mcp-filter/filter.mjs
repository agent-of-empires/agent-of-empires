// Sits between an agent and one stdio MCP server and holds back switched-off tools.
// Usage: node filter.mjs <policy json> <command> [args...]
// The policy is {"read": bool, "write": bool, "tools": {name: [if read-only, otherwise]}}.
// Stdout carries only JSON-RPC lines.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";

const [rawPolicy, command, ...args] = process.argv.slice(2);
const policy = JSON.parse(rawPolicy);
const OWN_ID = `aoe-tool-filter-${randomUUID()}-`;
const LIST_PAGES = 20;
const LIST_TIMEOUT_MS = 30_000;
const CURSORS = 1_000;
const EXIT_GRACE_MS = 2_000;
const META = "_meta";
const OFF_TEXT = "This tool is switched off by an MCP tool setting.";

// Tool name to its readOnlyHint, from every list the server has sent.
const hints = new Map();
const own = new Map();
let asked = 0;

// Ids of calls waiting to be classified; a cancelled one must never reach the server.
const held = new Set();

const child = spawn(command, args, { stdio: ["pipe", "pipe", "inherit"] });
child.on("error", () => process.exit(127));
child.on("exit", (code) => {
  const finish = () => process.stdout.write("", () => process.exit(code ?? 1));
  // The pipe may still hold replies. A process the server started can keep it open for good,
  // so silence also ends the wait, unless it is the agent that is not reading.
  let timer;
  const wait = () => {
    clearTimeout(timer);
    timer = setTimeout(() => (child.stdout.isPaused() && !unread ? wait() : finish()), EXIT_GRACE_MS);
  };
  if (child.stdout.readableEnded) {
    finish();
  } else {
    child.stdout.on("data", wait).once("end", finish);
    wait();
  }
});
child.stdin.on("error", () => {});
// Nobody reads any more: end the server too, which may ignore a closed stdin.
let unread = false;
process.stdout.on("error", () => {
  unread = true;
  child.kill();
  setTimeout(() => child.kill("SIGKILL"), EXIT_GRACE_MS);
});
for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) {
  process.on(signal, () => child.kill(signal));
}

// A slow agent stops the server's output instead of growing this process.
function write(line) {
  if (!process.stdout.write(`${line}\n`) && !child.stdout.isPaused()) {
    child.stdout.pause();
    process.stdout.once("drain", () => child.stdout.resume());
  }
}
// Arguments, ids and schemas may hold numbers JavaScript would rewrite, so those cross the
// parse as marked strings. The token pattern takes whole strings first, so digits in text are left alone.
const TOKEN = /"[^"\\]*(?:\\.[^"\\]*)*"|-?\d[\d.eE+-]*/g;
const BIG = `${OWN_ID}n`;
// Only a valid JSON number, so a malformed one still fails to parse.
const NUMBER = /^-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?$/;
const HELD = new RegExp(`"${BIG}(-?\\d[\\d.eE+-]*)"`, "g");
const exact = (line) =>
  JSON.parse(
    line.replace(TOKEN, (token) =>
      NUMBER.test(token) && String(Number(token)) !== token ? `"${BIG}${token}"` : token,
    ),
  );
const serialize = (message) => JSON.stringify(message).replace(HELD, "$1");

// One key for every spelling of a number, so `1` finds `1.0`; a string id never equals it.
function idKey(id) {
  const marked = typeof id === "string" && id.startsWith(BIG);
  if (!marked && typeof id !== "number") {
    return typeof id === "string" ? `s${id}` : id;
  }
  const token = marked ? id.slice(BIG.length) : String(id);
  const [, sign, whole, fraction = "", exponent = "0"] = /^(-?)(\d+)(?:\.(\d+))?(?:[eE]([+-]?\d+))?$/.exec(token) ?? [];
  const digits = `${whole}${fraction}`.replace(/^0+/, "");
  let end = digits.length;
  while (digits[end - 1] === "0") {
    end -= 1;
  }
  if (end === 0) {
    return "n0";
  }
  const scale = BigInt(exponent) - BigInt(fraction.length) + BigInt(digits.length - end);
  return `n${sign}${digits.slice(0, end)}e${scale}`;
}

const toAgent = (message) => write(serialize(message));

const classes = (tool) => (Object.hasOwn(policy.tools, tool) ? policy.tools[tool] : [policy.read, policy.write]);
const allows = (tool, readOnly) => classes(tool)[readOnly === true ? 0 : 1];

// A list asked for before the server's last change says nothing about its tools now.
// A cursor from before the change still pages through the old list.
let version = 0;
const listed = new Map();
const cursors = new Set();

function toServer(message) {
  if (message.method === "tools/list") {
    const cursor = message.params?.cursor;
    listed.set(idKey(message.id), cursor === undefined || cursors.has(cursor) ? version : undefined);
  }
  child.stdin.write(`${serialize(message)}\n`);
}

function learn(tools) {
  for (const tool of tools) {
    if (typeof tool?.name === "string") {
      hints.set(tool.name, tool.annotations?.readOnlyHint === true);
    }
  }
}

function remember(cursor) {
  if (typeof cursor === "string") {
    cursors.add(cursor);
    if (cursors.size > CURSORS) {
      cursors.delete(cursors.values().next().value);
    }
  }
}

function askPage(params) {
  asked += 1;
  const id = `${OWN_ID}${asked}`;
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      own.delete(id);
      listed.delete(idKey(id));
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
  // Once more if the tools change while they are being listed.
  for (let attempt = 0; attempt < 2 && !hints.has(tool); attempt += 1) {
    const asked = version;
    let cursor;
    for (let page = 0; page < LIST_PAGES && !hints.has(tool); page += 1) {
      const result = await askPage({ ...(meta && { [META]: meta }), ...(cursor && { cursor }) });
      cursor = result?.nextCursor;
      if (!cursor || asked !== version) {
        break;
      }
    }
    if (asked === version) {
      break;
    }
  }
  return hints.get(tool);
}

async function call(message) {
  const tool = message.params?.name;
  let allowed = false;
  if (typeof tool === "string" && !tool.startsWith(BIG)) {
    const [read, write] = classes(tool);
    if (read === write) {
      allowed = read;
    } else {
      held.add(idKey(message.id));
      const readOnly = hints.get(tool) ?? (await classify(tool, message.params[META]));
      if (!held.delete(idKey(message.id))) {
        return;
      }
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

function parsed(line) {
  try {
    const message = exact(line);
    // One message per line; MCP has no batches since 2025-06-18.
    return message !== null && typeof message === "object" && !Array.isArray(message) ? message : undefined;
  } catch {
    return undefined;
  }
}

// One message per `\n`. Unlike readline, which also ends a line at U+2028 and U+2029, both
// legal inside a JSON string.
function lines(stream, onLine, onClose) {
  let partial = [];
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    const parts = chunk.split("\n");
    partial.push(parts[0]);
    if (parts.length > 1) {
      parts[0] = partial.join("");
      partial = [parts.pop()];
      parts.forEach(onLine);
    }
  });
  stream.on("end", () => {
    const rest = partial.join("");
    if (rest) {
      onLine(rest);
    }
    onClose();
  });
}

// Some servers match keys regardless of case, so another spelling could override a checked one.
const ENVELOPE = ["jsonrpc", "id", "method", "params", "result", "error"];
const plain = (message) =>
  Object.keys(message).every((key) => ENVELOPE.includes(key)) &&
  Object.keys(message.params ?? {}).every((key) => key === "name" || key.toLowerCase() !== "name");

function fromAgent(line) {
  if (line.trim().length === 0) {
    return;
  }
  // The server gets the message as checked, not the line as sent.
  const message = parsed(line);
  if (message === undefined || !plain(message)) {
    toAgent({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid Request" } });
  } else if (message.method === "tools/call") {
    void call(message);
  } else if (message.method !== "notifications/cancelled" || !held.delete(idKey(message.params?.requestId))) {
    if (message.method === "notifications/cancelled") {
      listed.delete(idKey(message.params?.requestId));
    }
    toServer(message);
  }
}

function fromServer(line) {
  const message = parsed(line);
  if (message === undefined) {
    return;
  }
  if (message.method === "notifications/tools/list_changed") {
    hints.clear();
    cursors.clear();
    version += 1;
  }
  const tools = message.result?.tools;
  if (message.method === undefined) {
    const key = idKey(message.id);
    if (Array.isArray(tools) && listed.get(key) === version) {
      learn(tools);
      remember(message.result.nextCursor);
    }
    listed.delete(key);
    // Also a reply that came after its timeout, which the agent never asked for.
    if (typeof message.id === "string" && message.id.startsWith(OWN_ID)) {
      own.get(message.id)?.(message.result);
      own.delete(message.id);
      return;
    }
  }
  if (Array.isArray(tools)) {
    message.result.tools = tools.filter((tool) => allows(tool?.name, tool?.annotations?.readOnlyHint));
    toAgent(message);
  } else {
    write(line);
  }
}

lines(process.stdin, fromAgent, () => child.stdin.end());
lines(child.stdout, fromServer, () => {});
