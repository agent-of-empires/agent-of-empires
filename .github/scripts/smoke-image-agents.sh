#!/usr/bin/env bash
# Run inside the built image, without credentials or network-backed inference.
set -euo pipefail

# Keep each agent named in the Actions log so a missing/broken installer is
# actionable. `--version` is an offline command for all shipped agents.
for agent in claude opencode vibe hermes codex gemini agy cursor-agent copilot pi omp kiro-cli qwen kimi prime-agent; do
  echo "::group::Agent smoke: $agent"
  command -v "$agent"
  timeout 60 "$agent" --version </dev/null
  echo '::endgroup::'
done

# These are protocol adapters, not standalone agents. Starting one would wait
# for ACP input rather than report a version.
for adapter in claude-agent-acp codex-acp pi-acp; do
  command -v "$adapter"
done

if [ "${1:-}" = dev ]; then
  for tool in rustc cargo uv node npm pnpm bun gh tmux; do
    echo "::group::Dev tool smoke: $tool"
    command -v "$tool"
    if [ "$tool" = tmux ]; then
      timeout 60 "$tool" -V </dev/null
    else
      timeout 60 "$tool" --version </dev/null
    fi
    echo '::endgroup::'
  done
fi
