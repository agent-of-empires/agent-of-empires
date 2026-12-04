// Bridges a stdio MCP client to one AoE MCP endpoint over the daemon's unix socket.
// Usage: node forward.mjs <socket> <plugin id> <server>
//        node forward.mjs <socket> --oauth <key id>
// Env: AOE_PLUGIN_MCP_TOKEN (the derived credential), AOE_PLUGIN_MCP_SESSION (the session id),
// AOE_PLUGIN_MCP_HEADERS (optional JSON object of the server's own X- headers).
// Stdout carries only JSON-RPC lines; the credential is never printed.
import http from "node:http";
import readline from "node:readline";
import { StringDecoder } from "node:string_decoder";

const [socketPath, first, second] = process.argv.slice(2);
const token = process.env.AOE_PLUGIN_MCP_TOKEN ?? "";
const session = process.env.AOE_PLUGIN_MCP_SESSION ?? "";
const EXTRA_NAME = /^x-[a-z0-9_-]+$/;
const EXTRA_VALUE = /^[\x20-\x7e\t]*$/;
const extra = extraHeaders(process.env.AOE_PLUGIN_MCP_HEADERS);
const oauth = first === "--oauth";
const endpoint = oauth ? `/mcp/oauth/${second}` : `/mcp/plugins/${first}/${second}`;
// The socket router accepts only this Host.
const HOST = "aoe-plugin-mcp.invalid";
// Idle limit for one forwarded call, above the daemon's 600 s ceiling; any received bytes reset it.
const TIMEOUT_MS = 610_000;
const STREAM_IDLE_MS = 1_800_000;
const EXIT_GRACE_MS = 2_000;
const STREAM_LINGER_MS = 500;
// Calls forwarded at once. A slot is held until the reply is flushed to stdout, so a slow
// reader holds back new calls instead of buffering replies without limit. Calls beyond it wait
// in a bounded queue and are refused with an error past that; stdin is always read, so a
// cancel is handled at once. Control messages (initialize, ping, notifications) skip the limit.
const MAX_IN_FLIGHT = 16;
const MAX_QUEUED = 64;
const META_VERSION = "io.modelcontextprotocol/protocolVersion";
const VERSION_SHAPE = /^\d{4}-\d{2}-\d{2}$/;
const METHOD_SHAPE = /^[A-Za-z0-9_./-]+$/;
// From this revision on the server checks Mcp-Method and Mcp-Name against the body.
const STANDARD_HEADERS = "2026-07-28";
const SESSION_ID_SHAPE = /^[\x21-\x7e]+$/;
const REFUSAL_LIMIT = 1000;
const MAX_BUFFERED = 4 * 1024 * 1024;
const PROXY_REFUSAL_HEADER = "aoe-mcp-proxy-refusal";
const UNSAFE_TEXT =
  /[\u0000-\u001f\u007f-\u009f­؜᠎​-‏‪-‮⁠-⁯﻿￹-￻]+/g;
const NAME_PARAM = {
  "tools/call": "name",
  "prompts/get": "name",
  "resources/read": "uri",
  "resources/subscribe": "uri",
  "resources/unsubscribe": "uri",
  "tasks/get": "taskId",
  "tasks/update": "taskId",
  "tasks/cancel": "taskId",
};

let negotiated;
let mcpSession;
let stdinClosed = false;
const inFlight = new Map();
const queue = [];
let pending = 0;
let active = 0;

process.stdout.on("error", () => process.exit(0));

function write(message, flushed) {
  return process.stdout.write(`${JSON.stringify(message)}\n`, flushed);
}

const held = new Set();

function hold(response) {
  response.pause();
  held.add(response);
  if (held.size === 1) {
    process.stdout.once("drain", () => {
      const resumed = [...held];
      held.clear();
      resumed.forEach((response) => response.resume());
    });
  }
}

// `process.exit` can drop stdout bytes still buffered in a pipe; the empty write's callback
// runs only after everything written before it has been flushed.
function exitAfterFlush() {
  process.stdout.write("", () => process.exit(0));
}

function isRequest(message) {
  return typeof message?.method === "string" && message.id !== undefined && message.id !== null;
}

function fail(message, code, text, flushed) {
  if (isRequest(message)) {
    write({ jsonrpc: "2.0", id: message.id, error: { code, message: text } }, flushed);
  } else {
    flushed?.();
  }
}

// SEP-2243 header values travel Base64-wrapped when they are not plain visible ASCII.
function headerValue(value) {
  const plain =
    /^[\x20-\x7e]*$/.test(value) &&
    !/^[ \t]|[ \t]$/.test(value) &&
    !(value.startsWith("=?base64?") && value.endsWith("?="));
  return plain ? value : `=?base64?${Buffer.from(value, "utf8").toString("base64")}?=`;
}

function extraHeaders(raw) {
  let parsed;
  try {
    parsed = JSON.parse(raw ?? "{}");
  } catch {
    return {};
  }
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    return {};
  }
  const kept = {};
  for (const [key, value] of Object.entries(parsed)) {
    const name = key.toLowerCase();
    if (
      EXTRA_NAME.test(name) &&
      !name.startsWith("x-aoe-") &&
      !name.startsWith("x-forwarded-") &&
      name !== "x-real-ip" &&
      typeof value === "string" &&
      EXTRA_VALUE.test(value)
    ) {
      kept[name] = value;
    }
  }
  return kept;
}

function headersFor(message, body) {
  const headers = {
    ...extra,
    host: HOST,
    authorization: `Bearer ${token}`,
    "x-aoe-session": session,
    accept: "application/json, text/event-stream",
    "content-type": "application/json",
    "content-length": Buffer.byteLength(body),
  };
  if (mcpSession !== undefined && message?.method !== "initialize") {
    headers["mcp-session-id"] = mcpSession;
  }
  const meta = message?.params?._meta?.[META_VERSION];
  const version = typeof meta === "string" ? meta : message?.method === "initialize" ? undefined : negotiated;
  if (typeof version !== "string") {
    return headers;
  }
  if (!VERSION_SHAPE.test(version)) {
    throw new Error("invalid protocol version");
  }
  headers["mcp-protocol-version"] = version;
  if (version >= STANDARD_HEADERS && typeof message.method === "string") {
    if (!METHOD_SHAPE.test(message.method)) {
      throw new Error("invalid method");
    }
    headers["mcp-method"] = message.method;
    const name = message.params?.[NAME_PARAM[message.method]];
    if (typeof name === "string") {
      headers["mcp-name"] = headerValue(name);
    }
  }
  return headers;
}

function isJsonRpc(value) {
  return value !== null && typeof value === "object" && value.jsonrpc === "2.0";
}

function parsed(text) {
  try {
    const value = JSON.parse(text);
    return Array.isArray(value) ? value : [value];
  } catch {
    return [];
  }
}

function eventData(event) {
  return event
    .split(/\r?\n/)
    .filter((line) => line.startsWith("data:"))
    .map((line) => line.slice(5).replace(/^ /, ""))
    .join("\n");
}

function printable(text) {
  return text.replace(UNSAFE_TEXT, " ").trim().slice(0, REFUSAL_LIMIT);
}

function refusal(response, body) {
  const status = response.statusCode;
  const plain = (response.headers["content-type"] ?? "").startsWith("text/plain");
  const marked = response.headers[PROXY_REFUSAL_HEADER] !== undefined;
  const text = marked && plain && status >= 400 ? printable(body) : "";
  if (text.length > 0) {
    return text;
  }
  if (marked) {
    return `The AoE MCP endpoint answered HTTP ${status} without a JSON-RPC reply.`;
  }
  return `The MCP server answered HTTP ${status}.`;
}

function idle() {
  return pending === 0 && queue.length === 0;
}

function settle() {
  pending -= 1;
  pump();
  if (stdinClosed && idle()) {
    exitAfterFlush();
  }
}

function pump() {
  while (queue.length > 0 && active < MAX_IN_FLIGHT) {
    const { message, line } = queue.shift();
    forward(message, line, true);
  }
}

function isControl(message) {
  return !isRequest(message) || message.method === "initialize" || message.method === "ping";
}

function forward(message, body, counted) {
  let headers;
  try {
    headers = headersFor(message, body);
  } catch {
    fail(message, -32600, "Invalid protocol version or method.");
    return;
  }
  pending += 1;
  if (counted) {
    active += 1;
  }
  let settled = false;
  let answered = false;
  let replied = false;
  const finish = () => {
    if (!settled) {
      settled = true;
      if (counted) {
        active -= 1;
      }
      if (isRequest(message)) {
        inFlight.delete(message.id);
      }
      settle();
    }
  };
  const request = http.request(
    { socketPath, path: endpoint, method: "POST", headers, timeout: TIMEOUT_MS },
    (response) => {
      const sent = headers["mcp-session-id"];
      if (response.statusCode === 404 && sent !== undefined && mcpSession === sent) {
        mcpSession = undefined;
      }
      const assigned = response.headers["mcp-session-id"];
      if (
        message.method === "initialize" &&
        typeof assigned === "string" &&
        SESSION_ID_SHAPE.test(assigned)
      ) {
        mcpSession = assigned;
      }
      const stream = (response.headers["content-type"] ?? "").includes("text/event-stream");
      if (oauth && stream) {
        request.setTimeout(STREAM_IDLE_MS);
      }
      const decoder = new StringDecoder("utf8");
      let buffered = "";
      let bufferedBytes = 0;
      let written = 0;
      const emit = (value) => {
        if (!isJsonRpc(value)) {
          return;
        }
        if (message.method === "initialize" && typeof value.result?.protocolVersion === "string") {
          negotiated = value.result.protocolVersion;
        }
        const matching = isRequest(message) && value.id === message.id && value.method === undefined;
        if (matching) {
          replied = true;
        }
        written += 1;
        const accepted = write(value);
        if (matching && stream) {
          process.stdout.write("", finish);
          setTimeout(() => {
            answered = true;
            request.destroy();
          }, STREAM_LINGER_MS).unref();
        }
        if (!accepted && stream) {
          hold(response);
        }
      };
      const drain = (final) => {
        if (!stream) {
          return;
        }
        const events = buffered.split(/\r?\n\r?\n/);
        buffered = final ? "" : events.pop();
        bufferedBytes = Buffer.byteLength(buffered);
        for (const event of events) {
          const data = eventData(event);
          if (data.length > 0) {
            parsed(data).forEach(emit);
          }
        }
      };
      const done = () => {
        if (replied || (!isRequest(message) && written > 0)) {
          process.stdout.write("", finish);
        } else {
          return false;
        }
        return true;
      };
      response.on("data", (chunk) => {
        if (answered) {
          return;
        }
        buffered += decoder.write(chunk);
        bufferedBytes += chunk.length;
        drain(false);
        if (bufferedBytes > MAX_BUFFERED) {
          answered = true;
          request.destroy();
          if (!done()) {
            fail(message, -32603, "The MCP reply exceeds the 4 MiB the AoE forwarder buffers.", finish);
          }
        }
      });
      response.on("error", () => {});
      response.on("close", () => {
        if (answered) {
          return;
        }
        answered = true;
        if (done()) {
          return;
        }
        if (!settled && !request.cancelledByClient) {
          fail(message, -32603, "The AoE MCP endpoint closed the reply early.", finish);
        } else {
          finish();
        }
      });
      response.on("end", () => {
        if (answered) {
          return;
        }
        answered = true;
        buffered += decoder.end();
        if (stream) {
          drain(true);
        } else if (buffered.length > 0) {
          parsed(buffered).forEach(emit);
        }
        if (!done()) {
          fail(message, -32603, written > 0 ? "The AoE MCP endpoint ended the reply without an answer." : refusal(response, buffered), finish);
        }
      });
    },
  );
  if (isRequest(message)) {
    inFlight.set(message.id, request);
  }
  request.on("timeout", () => request.destroy(new Error("timeout")));
  request.on("error", (error) => {
    if (answered) {
      return;
    }
    if (replied) {
      answered = true;
      process.stdout.write("", finish);
      return;
    }
    if (!settled && !request.cancelledByClient) {
      const cause = error.message === "timeout" ? "timed out" : `is unreachable (${error.code ?? "error"})`;
      fail(message, -32603, `The AoE MCP socket ${cause}.`, finish);
    } else {
      finish();
    }
  });
  request.end(body);
}

// A cancelled request is abandoned: the endpoint stops the worker call when the connection drops.
function cancel(message) {
  if (message?.method !== "notifications/cancelled") {
    return;
  }
  const id = message.params?.requestId;
  const queued = queue.findIndex((item) => item.message.id === id);
  if (queued !== -1) {
    queue.splice(queued, 1);
    return;
  }
  const request = inFlight.get(id);
  if (request) {
    request.cancelledByClient = true;
    request.destroy();
  }
}

const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on("line", (line) => {
  if (line.trim().length === 0) {
    return;
  }
  let message;
  try {
    message = JSON.parse(line);
  } catch {
    write({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
    return;
  }
  // One message per line; MCP has no batches since 2025-06-18.
  if (message === null || typeof message !== "object" || Array.isArray(message)) {
    write({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid Request" } });
    return;
  }
  cancel(message);
  if (isControl(message)) {
    forward(message, line, false);
  } else if (active < MAX_IN_FLIGHT && queue.length === 0) {
    forward(message, line, true);
  } else if (queue.length < MAX_QUEUED) {
    queue.push({ message, line });
  } else {
    fail(message, -32000, "Too many requests in flight; retry later.");
  }
});
input.on("close", () => {
  stdinClosed = true;
  if (idle()) {
    exitAfterFlush();
    return;
  }
  setTimeout(() => process.exit(0), EXIT_GRACE_MS).unref();
});
