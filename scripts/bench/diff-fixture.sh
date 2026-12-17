#!/usr/bin/env bash
# Builds the repo from issue #5800 that freezes the TUI diff view.
# Usage: diff-fixture.sh [dir]   (default /tmp/aoe-diff-bench)
set -euo pipefail

dir="${1:-/tmp/aoe-diff-bench}"
if [ -e "$dir" ]; then
  echo "refusing to reuse existing $dir" >&2
  exit 1
fi

git clone --depth 1 https://github.com/torvalds/linux "$dir"
cd "$dir"
git checkout -q -B master

seq 1 23000 | sed 's/^/dep-/' > big.lock
git add big.lock
git -c user.name=bench -c user.email=bench@example.com commit -q -m "add big.lock"

git checkout -q -b bench
{ seq 1 10000 | sed 's/^/dep-/'; seq 1 10000 | sed 's/^/new-/'; } > big.lock

for i in $(seq 1 100); do
  mkdir -p "untracked/$i"
  for j in $(seq 1 100); do
    echo x > "untracked/$i/$j"
  done
done

git ls-files 'drivers/*.c' | head -200 | while read -r f; do
  echo '// bench' >> "$f"
done

echo "fixture ready in $dir on branch bench (base: master)"
