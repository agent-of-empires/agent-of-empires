"""Exercise the real client in a PTY against private HTTP/WebSocket/SSH fixtures."""
import base64
import hashlib
import json
import os
import pathlib
import pty
import select
import signal
import shlex
import socket
import socketserver
import struct
import sys
import tempfile
import threading
import fcntl
import termios
from urllib.parse import urlsplit

binary = pathlib.Path(sys.argv[1]).resolve()
fixture = tempfile.TemporaryDirectory(prefix="aoer-", dir="/tmp/opencode" if pathlib.Path("/tmp/opencode").is_dir() else "/tmp")
root = pathlib.Path(fixture.name)
uploads, inputs = [], []
condition = threading.Condition()


def wait_for(predicate, message, timeout=10):
    with condition:
        if not condition.wait_for(predicate, timeout):
            raise AssertionError(message)


def frame(stream, value):
    data = json.dumps(value).encode()
    header = bytes([0x81, len(data)]) if len(data) < 126 else b"\x81\x7e" + struct.pack("!H", len(data))
    stream.write(header + data)
    stream.flush()


def screen(stream, content):
    frame(stream, {"type": "frame", "seq": 1, "content": content, "rows": 23,
                   "history": 0, "cursor": {"x": 0, "y": 0}, "altScreen": True,
                   "mouse": False, "mouseSgr": True, "pane0": None})


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        line = self.rfile.readline().decode()
        if not line: return
        method, path, _ = line.split()
        path = urlsplit(path).path
        print('fixture request:', method, path, file=sys.stderr)
        headers = {}
        while True:
            line = self.rfile.readline()
            if line == b"\r\n": break
            key, value = line.decode().split(":", 1)
            headers[key.lower()] = value.strip()
        if headers.get("upgrade", "").lower() == "websocket":
            accept = base64.b64encode(hashlib.sha1((headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            self.wfile.write(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n".encode())
            self.wfile.flush()
            screen(self.wfile, "fixture-live-ready")
            while True:
                head = self.rfile.read(2)
                if len(head) != 2: return
                opcode, length = head[0] & 15, head[1] & 127
                if length == 126: length = struct.unpack("!H", self.rfile.read(2))[0]
                elif length == 127: length = struct.unpack("!Q", self.rfile.read(8))[0]
                mask = self.rfile.read(4) if head[1] & 128 else b"\0" * 4
                data = self.rfile.read(length)
                data = bytes(byte ^ mask[i % 4] for i, byte in enumerate(data))
                if opcode == 8: return
                if opcode == 2:
                    with condition:
                        inputs.append(("binary", data.decode()))
                        condition.notify_all()
                    screen(self.wfile, "typed-ack")
                if opcode == 1:
                    value = json.loads(data)
                    if value["type"] == "resize":
                        frame(self.wfile, {"type": "size_owner", "is_owner": False})
                    elif value["type"] == "claim":
                        frame(self.wfile, {"type": "size_owner", "is_owner": True})
                        screen(self.wfile, "owner-ack")
                    elif value["type"] == "paste":
                        with condition:
                            inputs.append(("paste", value))
                            condition.notify_all()
                        screen(self.wfile, "Image queued")
            return
        body = self.rfile.read(int(headers.get("content-length", "0")))
        if path == "/api/sessions":
            value = {"sessions": [{"id": "fixture", "title": "Fixture session", "project_path": "/fixture",
                                    "view": "terminal", "status": "Running"}]}
        elif path == "/api/sessions/fixture/paste-image":
            with condition:
                uploads.append(json.loads(body))
                condition.notify_all()
            value = {"path": "/fixture/.aoe-pasted-images/image.png"}
        else:
            value = {"entries": [], "notifications": []}
        data = json.dumps(value).encode()
        self.wfile.write(f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len(data)}\r\nConnection: close\r\n\r\n".encode() + data)


class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True


socket_path = root / "daemon.sock"
server = Server(str(socket_path), Handler)
thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()
helpers = root / "bin"
helpers.mkdir()
proxy = helpers / "ssh"
proxy.write_text(f"#!{sys.executable}\n" + """
import os,socket,socketserver,sys,threading
args=sys.argv[1:]
if '-L' not in args:
 print(os.environ['FIXTURE_SOCKET']);sys.exit(0)
local,target=args[args.index('-L')+1].split(':',1)
assert args[args.index('-S')+1] == 'none', 'forward must not use an SSH multiplex master'
class Handler(socketserver.BaseRequestHandler):
 def handle(self):
  remote=socket.socket(socket.AF_UNIX);remote.connect(target)
  def copy(source,dest):
   try:
    while True:
     data=source.recv(65536)
     if not data:break
     dest.sendall(data)
   finally:
    try:dest.shutdown(socket.SHUT_WR)
    except OSError:pass
  t=threading.Thread(target=copy,args=(self.request,remote),daemon=True);t.start()
  copy(remote,self.request);t.join();remote.close()
class Server(socketserver.ThreadingUnixStreamServer):daemon_threads=True
Server(local,Handler).serve_forever()
""")
proxy.chmod(0o700)
(helpers / "wl-paste").write_text(f"#!{sys.executable}\nimport sys\nsys.stdout.buffer.write(b'\\x89PNG\\r\\n\\x1a\\nfixture')\n")
(helpers / "wl-copy").write_text(f"#!{sys.executable}\nimport os, pathlib, sys\npathlib.Path(os.environ['COPY_CAPTURE']).write_bytes(sys.stdin.buffer.read())\n")
for name in ["wl-paste", "wl-copy"]: (helpers / name).chmod(0o700)
pid, terminal = pty.fork()
if pid == 0:
    os.environ.update({"PATH": str(helpers) + ":/usr/bin:/bin", "FIXTURE_SOCKET": str(socket_path),
        "COPY_CAPTURE": str(root / "copied"), "WAYLAND_DISPLAY": "fixture", "HOME": str(root),
        "XDG_CONFIG_HOME": str(root / "config"), "TERM": "xterm-256color", "TMPDIR": str(root)})
    os.environ.pop("AOE_DAEMON_URL", None)
    os.execv(str(binary), [str(binary), "--remote", "fixture-host", "--remote-picker"])
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
output = bytearray()
stopped = threading.Event()


def drain():
    try:
        while not stopped.is_set():
            ready, _, _ = select.select([terminal], [], [], .1)
            if ready:
                data = os.read(terminal, 65536)
                if not data: break
                with condition:
                    output.extend(data)
                    condition.notify_all()
    except OSError: pass


reader = threading.Thread(target=drain, daemon=True)
reader.start()
child_status = None
waiter = None
try:
    wait_for(lambda: b"Fixture session" in output, "remote terminal Session missing from picker")
    os.write(terminal, b"\r")
    wait_for(lambda: b"fixture-live-ready" in output and b"View only" in output, "live terminal did not open")
    os.write(terminal, b"a\x16\x0f")
    wait_for(lambda: b"owner-ack" in output, "ownership claim not processed")
    assert not uploads and not inputs, "view-only input escaped the owner gate"
    os.write(terminal, b"a")
    wait_for(lambda: ("binary", "a") in inputs, "owned key not delivered")
    os.write(terminal, b"\x16")
    wait_for(lambda: len(uploads) == 1 and any(kind == "paste" for kind, _ in inputs), "clipboard image not uploaded/pasted")
    sent = next(value for kind, value in inputs if kind == "paste")
    assert sent["submit"] is False and shlex.split(sent["text"]) == ["/fixture/.aoe-pasted-images/image.png"]
    assert [(kind, value) for kind, value in inputs if kind == "binary"] == [("binary", "a")]
    wait_for(lambda: b"Image queued" in output, "image paste acknowledgement missing")
    os.write(terminal, b"\x1b[<0;1;1M\x1b[<32;5;1M\x1b[<0;5;1m")
    wait_for(lambda: (root / "copied").exists() and (root / "copied").read_text() == "Image", "selection copy did not complete")
    assert (root / "copied").read_text() == "Image"
    os.write(terminal, b"\x11")
    wait_for(lambda: output.count(b"Fixture session") >= 2, "Ctrl+Q did not return to picker")
    os.write(terminal, b"q")
    # A dedicated waiter notifies the same condition as terminal output.
    def reap():
        global child_status
        _, child_status = os.waitpid(pid, 0)
        with condition:
            condition.notify_all()

    waiter = threading.Thread(target=reap, daemon=True)
    waiter.start()
    wait_for(lambda: child_status is not None, "client did not exit")
    status = child_status
    assert status == 0, f"client failed: {status}"
    assert not list(root.glob("aoe-ssh-*")), "SSH socket directory leaked"
    assert not any(p.is_file() for p in (root / 'config').rglob('*')), "remote client wrote local app data"
    print("PASS: real client PTY, SSH socket, terminal picker, owner gate, local PNG upload, no Enter, selection clipboard, clean exit, no local migration")
except Exception:
    print('PTY fixture output:', repr(bytes(output[-6000:])), file=sys.stderr)
    raise
finally:
    stopped.set()
    if child_status is None:
        try: os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError: pass
        if waiter is None:
            os.waitpid(pid, 0)
        else:
            waiter.join(timeout=3)
    os.close(terminal)
    server.shutdown()
    server.server_close()
    fixture.cleanup()
