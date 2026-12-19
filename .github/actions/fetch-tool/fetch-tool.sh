#!/usr/bin/env bash
set -euo pipefail

# fetch-tool.sh node|kache: see action.yml. Bump a version together with its URL
# and digests, which are the `digest` fields of the GitHub release's assets.
#
#   --self-test   Checks the download against a local server.

# A try ends after this long without an answer.
STALL_SECONDS=20

pins() {
  local platform="$RUNNER_OS-$RUNNER_ARCH"
  case "$1" in
    node)
      version=22.24.0
      # The workflows ask for '22', so any cached 22.x will do.
      cached='22.*'
      url=https://github.com/actions/node-versions/releases/download/22.24.0-48338058216/node-$version
      case "$platform" in
        Linux-X64) url+=-linux-x64.tar.gz sha=b66ad78c49f585ad681043b560a050821249d567aa3a0af8b38d6b4987677506 ;;
        Linux-ARM64) url+=-linux-arm64.tar.gz sha=6ba428705ca1f043787c74614a02af960b3f2f4203810a86967a5a5a9f61ff2b ;;
        macOS-ARM64) url+=-darwin-arm64.tar.gz sha=1568511dce5326142a25442f12814102670ed07957bedda6eb67734f5cc9c19f ;;
        *) sha= ;;
      esac
      ;;
    kache)
      version=2.0.0
      cached=$version
      url=https://github.com/kunobi-ninja/kache/releases/download/v$version/kache
      case "$platform" in
        Linux-X64) url+=-x86_64-unknown-linux-musl.tar.gz sha=6c59665faf1b14d0944391e6f2a1b510195e6be92c63060a9d1770ed00676824 ;;
        Linux-ARM64) url+=-aarch64-unknown-linux-musl.tar.gz sha=8c5ca4d1d4b6fc66e5175c8a1150e1daa85099080646322058d9083c72986bba ;;
        macOS-ARM64) url+=-aarch64-apple-darwin.tar.gz sha=b46139f7d42895c62962450886dd35f4554c17531209ea69b2db053d2a142bcb ;;
        *) sha= ;;
      esac
      ;;
    *) echo "::error::Unknown tool $1"; return 1 ;;
  esac
}

# install <tool> <version> <cached versions> <url> <sha256>
# Writes the layout of @actions/tool-cache: <tool>/<version>/<arch> and <arch>.complete.
install() {
  local arch dir archive
  arch="$(echo "$RUNNER_ARCH" | tr '[:upper:]' '[:lower:]')"
  if compgen -G "$RUNNER_TOOL_CACHE/$1/$3/$arch.complete" >/dev/null; then
    echo "$1 is already in the tool cache."
    return 0
  fi
  archive="$RUNNER_TEMP/fetch-$1.tar.gz"
  if ! curl --fail --silent --show-error --location --output "$archive" \
    --connect-timeout "$STALL_SECONDS" --speed-limit 100000 --speed-time "$STALL_SECONDS" \
    --max-time 90 --retry 3 --retry-all-errors "$4"; then
    echo "::warning::Could not fetch $1 $2; the next action downloads it by itself."
    return 0
  fi
  if ! echo "$5  $archive" | shasum -a 256 --check --status; then
    echo "::error::Checksum mismatch for $4"
    return 1
  fi
  dir="$RUNNER_TOOL_CACHE/$1/$2/$arch"
  rm -rf "$dir"
  mkdir -p "$dir"
  tar -xzf "$archive" -C "$dir"
  rm "$archive"
  touch "$dir.complete"
  echo "Put $1 $2 into the tool cache."
}

run() {
  local version cached url sha
  pins "$1"
  echo "version=$version" >>"$GITHUB_OUTPUT"
  if [ -z "$sha" ]; then
    echo "No pinned $1 for $RUNNER_OS-$RUNNER_ARCH; the next action downloads it."
    return 0
  fi
  install "$1" "$version" "$cached" "$url" "$sha"
}

self_test() {
  local dir sha url out
  fail() { echo "FAIL: $*" >&2; exit 1; }
  ok() { echo "ok: $*"; }
  dir="$(mktemp -d)"
  # shellcheck disable=SC2064
  trap "rm -rf '$dir'" EXIT
  export RUNNER_TOOL_CACHE="$dir/cache" RUNNER_TEMP="$dir" RUNNER_ARCH=X64
  STALL_SECONDS=1
  mkdir -p "$dir/src/bin"
  echo hi >"$dir/src/bin/tool"
  tar -czf "$dir/tool.tar.gz" -C "$dir/src" .
  sha="$(shasum -a 256 "$dir/tool.tar.gz" | cut -d' ' -f1)"

  # Never answers its first connection, then serves the archive.
  python3 - "$dir" <<'PY' &
import pathlib, socket, sys
root = pathlib.Path(sys.argv[1])
body = (root / "tool.tar.gz").read_bytes()
server = socket.create_server(("127.0.0.1", 0))
(root / "port.tmp").write_text(str(server.getsockname()[1]))
(root / "port.tmp").rename(root / "port")
silent = server.accept()
server.settimeout(30)
while True:
    conn, _ = server.accept()
    conn.recv(65536)
    conn.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
    conn.close()
PY
  # shellcheck disable=SC2064
  trap "kill $! 2>/dev/null; rm -rf '$dir'" EXIT
  for _ in $(seq 100); do [ -e "$dir/port" ] && break; sleep 0.1; done
  url="http://127.0.0.1:$(cat "$dir/port")/tool.tar.gz"

  # The outer limit stands in for the minutes a client without limits waits.
  export -f install
  export STALL_SECONDS
  timeout 10 bash -c 'install "$@"' _ tool 1.2.3 1.2.3 "$url" "$sha" >/dev/null 2>&1 ||
    fail "hung on a connection that never answers"
  [ "$(cat "$dir/cache/tool/1.2.3/x64/bin/tool")" = hi ] && [ -e "$dir/cache/tool/1.2.3/x64.complete" ] ||
    fail "wrong tool cache layout"
  ok "drops a silent connection and fills the tool cache on the next try"

  install tool 1.9.9 '1.*' http://127.0.0.1:1/none bad >/dev/null || fail "ignored a cached version"
  [ ! -e "$dir/cache/tool/1.9.9" ] || fail "fetched a cached tool"
  ok "downloads nothing when the tool is there"

  (install other 1.0.0 1.0.0 "$url" "$(printf %064d 0)" >/dev/null 2>&1) && fail "accepted a wrong checksum"
  [ ! -e "$dir/cache/other" ] || fail "kept a file with a wrong checksum"
  ok "fails on a wrong checksum"

  out="$(install gone 1.0.0 1.0.0 http://127.0.0.1:1/none "$sha" 2>/dev/null)" || fail "failed when nothing answers"
  [[ $out == ::warning::* ]] || fail "no warning: $out"
  ok "leaves the download to the next action when nothing answers"
  echo "self-test passed."
}

case "${1:-}" in
  --self-test) self_test ;;
  *) run "${1:?usage: $0 node|kache|--self-test}" ;;
esac
