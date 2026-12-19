#!/usr/bin/env bash
# Builds a large repo with a +10000/-13000 big.lock, for the #5800 benchmarks.
# Usage: diff-fixture.sh [dir]   (default /tmp/aoe-diff-bench)
set -euo pipefail

# Keep host hooks and signing out of every git call below.
export GIT_CONFIG_COUNT=2
export GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null
export GIT_CONFIG_KEY_1=commit.gpgsign GIT_CONFIG_VALUE_1=false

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
# Keep 10000 of the 23000 lines evenly spread and add a new line after each,
# so hunks alternate across the whole file (about +10000/-13000).
seq 1 23000 | awk '{ k = int($1 * 10000 / 23000); if (k != int(($1 - 1) * 10000 / 23000)) { print "dep-" $1; print "new-" k } }' > big.lock

for i in $(seq 1 100); do
  mkdir -p "untracked/$i"
  for j in $(seq 1 100); do
    echo x > "untracked/$i/$j"
  done
done

git ls-files 'drivers/*.c' | awk 'NR<=200' | while read -r f; do
  echo '// bench' >> "$f"
done

echo "fixture ready in $dir on branch bench (base: master)"
