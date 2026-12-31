#!/usr/bin/env python3
"""ACP peer for the real Docker lifecycle test; no provider or network access."""

import json
import pathlib
import sys


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def receive():
    return json.loads(sys.stdin.readline())


def request(method, params):
    send({"id": "probe", "method": method, "params": params})
    while True:
        reply = receive()
        if reply.get("id") == "probe":
            if "error" in reply:
                raise RuntimeError(reply["error"])
            return reply["result"]


CONVERSATION = "sandbox-probe-conversation"
cwd = None
loaded = False
for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if "id" not in message:
        continue
    params = message.get("params", {})
    if method == "initialize":
        result = {
            "protocolVersion": 1,
            "agentInfo": {"name": "sandbox-probe", "version": "1.0.0"},
            "agentCapabilities": {"loadSession": True},
            "authMethods": [],
        }
    elif method in ("session/new", "session/load"):
        if method == "session/load" and params.get("sessionId") != CONVERSATION:
            send({"id": message["id"], "error": {"code": -32602, "message": "unknown session"}})
            continue
        cwd = pathlib.Path(params["cwd"])
        loaded = method == "session/load"
        result = {} if loaded else {"sessionId": CONVERSATION}
    elif method == "session/prompt":
        session = {"sessionId": params["sessionId"]}
        content = params["prompt"][0]["text"]
        path = str(cwd / "sandbox-probe.txt")
        try:
            request("fs/write_text_file", {**session, "path": path, "content": content})
            written = request("fs/read_text_file", {**session, "path": path})
            terminal = request("terminal/create", {
                **session,
                "command": "/bin/sh",
                "args": ["-c", 'test -f /.dockerenv && cat "$1"', "sandbox-probe", path],
                "cwd": str(cwd),
            })
            terminal = {**session, "terminalId": terminal["terminalId"]}
            exit_status = request("terminal/wait_for_exit", terminal)
            output = request("terminal/output", terminal)
            request("terminal/release", terminal)
            text = f"fs={written['content']};terminal={output['output']};exit={exit_status.get('exitCode')};loaded={loaded}"
        except Exception as error:
            text = f"probe failed: {error}"
        send({"method": "session/update", "params": {
            **session, "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        }})
        result = {"stopReason": "end_turn"}
    else:
        send({"id": message["id"], "error": {"code": -32601, "message": method}})
        continue
    send({"id": message["id"], "result": result})
