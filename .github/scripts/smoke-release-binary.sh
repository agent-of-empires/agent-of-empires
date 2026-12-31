#!/usr/bin/env bash
# Smoke-run a packaged release binary exactly as a user would get it.
#
# Usage: smoke-release-binary.sh <tarball> <binary-name> <expected-version> [command prefix...]
#   e.g. smoke-release-binary.sh dist/aoe-darwin-amd64.tar.gz aoe-darwin-amd64 1.2.3 arch -x86_64
#
# Runs with a throwaway HOME and tmux socket, and a loopback daemon on a free
# port. Needs python3, curl, tar and tmux on PATH.
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: $0 <tarball> <binary-name> <expected-version> [command prefix...]" >&2
  exit 2
fi
TARBALL="$1"
NAME="$2"
EXPECTED="$3"
shift 3
# Optional command prefix, e.g. `arch -x86_64`.
PREFIX=("$@")

# Short path: the daemon's Unix socket path must fit in 104 bytes on macOS.
TMP="$(mktemp -d /tmp/aoe-smoke.XXXXXX)"
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$HOME/.config"
export AOE_TMUX_SOCKET="$TMP/tmux.sock"
mkdir -p "$HOME" "$TMP/pkg"
# Run the binary under its shipped name, as users do (see #6113).
BIN="$TMP/pkg/$NAME"
STARTED=0
DEADLINE_SECONDS="${SMOKE_DEADLINE_SECONDS:-30}"

# Bounded run of the binary; `timeout` is absent on stock macOS, so use python3.
run() {
  python3 -I -c '
import subprocess, sys
try:
    sys.exit(subprocess.run(sys.argv[1:], timeout=60, stdin=subprocess.DEVNULL).returncode)
except subprocess.TimeoutExpired:
    print("::error::command timed out: " + " ".join(sys.argv[1:]), file=sys.stderr)
    sys.exit(124)
' "$@"
}
aoe() { run ${PREFIX[@]+"${PREFIX[@]}"} "$BIN" "$@"; }

cleanup() {
  status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    tail -n 40 "$HOME"/.agent-of-empires/*.log "$HOME"/.config/agent-of-empires/*.log 2>/dev/null
  fi
  if [ "$STARTED" = 1 ]; then
    aoe serve --stop >/dev/null 2>&1
  fi
  tmux -S "$AOE_TMUX_SOCKET" kill-server >/dev/null 2>&1
  rm -rf "$TMP"
  exit "$status"
}
trap cleanup EXIT

fail() { echo "::error::smoke test: $*" >&2; exit 1; }

echo "== extract $TARBALL"
tar -xzf "$TARBALL" -C "$TMP/pkg"
[ -f "$TMP/pkg/$NAME" ] || fail "binary $NAME missing from tarball"
[ -x "$BIN" ] || fail "$NAME is not executable in the tarball"
[ -f "$TMP/pkg/LICENSE" ] || fail "LICENSE missing from tarball"
[ -f "$TMP/pkg/THIRD_PARTY_NOTICES.md" ] || fail "THIRD_PARTY_NOTICES.md missing from tarball"
[ -n "$(ls -A "$TMP/pkg/licenses" 2>/dev/null)" ] || fail "licenses/ missing or empty in the tarball"

echo "== --version"
OUT="$(aoe --version)"
echo "$OUT"
[ "${OUT##* }" = "$EXPECTED" ] || fail "version '$OUT' does not end with expected '$EXPECTED'"

echo "== completion bash"
COMPLETION="$(aoe completion bash)" || fail "completion bash exited nonzero"
[ -n "$COMPLETION" ] || fail "completion bash printed nothing"

PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"

echo "== serve on 127.0.0.1:$PORT"
STARTED=1
aoe serve --no-open --host 127.0.0.1 --port "$PORT" || fail "$NAME serve failed or timed out; may be the #6113 renamed-binary daemon bug"

# `aoe url` succeeds once the daemon wrote its URL file; `--status` exits non-zero until it is up.
END=$((SECONDS + DEADLINE_SECONDS))
until aoe serve --status >/dev/null 2>&1; do
  [ "$SECONDS" -lt "$END" ] || fail "$NAME daemon not up after ${DEADLINE_SECONDS}s; may be the #6113 renamed-binary daemon bug"
  sleep 1
done
aoe serve --status | sed "s/token=.*/token=<redacted>/"

# Token auth is the default, so the dashboard needs the daemon's own token.
TOKEN="$(aoe url --token-only)"
[ -n "$TOKEN" ] || fail "no auth token from 'aoe url --token-only'"
BASE="http://127.0.0.1:$PORT"

echo "== GET /"
curl -fsS --max-time 20 -H "Authorization: Bearer $TOKEN" "$BASE/" -o "$TMP/index.html"
echo "== GET /api/about"
curl -fsS --max-time 20 -H "Authorization: Bearer $TOKEN" "$BASE/api/about" -o "$TMP/about.json"
ASSET="$(python3 -I - "$TMP/index.html" "$TMP/about.json" "$BASE/" <<'PY'
import json, re, sys
from html.parser import HTMLParser
from urllib.parse import urljoin, urlsplit, urlunsplit

class ModuleEntries(HTMLParser):
    def __init__(self, base):
        super().__init__()
        self.base = base
        self.origin = urlsplit(base)[:2]
        self.entries = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        src = attrs.get("src")
        if tag != "script" or attrs.get("type") != "module" or not src:
            return
        try:
            url = urlsplit(urljoin(self.base, src))
        except ValueError:
            return  # An invalid URL cannot be the dashboard entry.
        match = re.fullmatch(r"/assets/(index-[A-Za-z0-9_-]+\.js)", url.path)
        if url[:2] == self.origin and match:
            self.entries.append((urlunsplit(("", "", url.path, url.query, "")), match[1]))

entries = ModuleEntries(sys.argv[3])
with open(sys.argv[1], encoding="utf-8") as index:
    entries.feed(index.read())
if len(entries.entries) != 1:
    sys.exit(f"expected one hashed dashboard module entry in index.html, found {entries.entries}")
asset, expected = entries.entries[0]
with open(sys.argv[2], encoding="utf-8") as about:
    build_id = json.load(about).get("web_build_id")
if build_id != expected:
    sys.exit(f"/api/about web_build_id {build_id!r} does not match module entry {expected!r}")
print(asset)
PY
)" || fail "served dashboard build does not match /api/about"

echo "== GET $ASSET"
curl -fsS --max-time 20 -H "Authorization: Bearer $TOKEN" "$BASE$ASSET" -o /dev/null

echo "== list --json"
aoe list --json | python3 -I -c 'import json, sys; json.load(sys.stdin)' || fail "list --json is not valid JSON"

echo "== serve --stop"
aoe serve --stop
STARTED=0
echo "smoke test passed"
