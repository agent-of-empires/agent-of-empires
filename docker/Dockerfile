# aoe-sandbox: Docker image for Agent of Empires sandbox sessions
# This image provides Claude Code, OpenCode, Mistral Vibe, Hermes, Codex CLI, Gemini CLI, Antigravity CLI, Cursor CLI, Copilot CLI, Pi, OMP, Kiro CLI, Qwen Code, Kimi Code, and Prime Agent in an isolated environment
# Build from the repo root, which also supplies the pinned ACP adapters:
#   docker build -f docker/Dockerfile --build-context adapters=acp-worker/adapters docker

FROM ubuntu:26.04

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    curl \
    git \
    build-essential \
    ca-certificates \
    gnupg \
    jq \
    python3 \
    openssh-client \
    ripgrep \
    fzf \
    unzip \
    zstd \
    && rm -rf /var/lib/apt/lists/*

# Install Node.js (required for Codex CLI)
RUN curl -fsSL https://deb.nodesource.com/setup_22.x | bash - \
    && apt-get install -y nodejs \
    && rm -rf /var/lib/apt/lists/*

# Run as root - IS_SANDBOX=1 allows Claude Code to use --dangerously-skip-permissions
WORKDIR /root

# Install Claude Code CLI (official installer)
RUN curl -fsSL https://claude.ai/install.sh | bash
ENV PATH="/root/.local/bin:${PATH}"

# Install Oh My Pi (OMP) using its official prebuilt-binary installer
RUN curl -fsSL https://omp.sh/install | sh

# Install OpenCode, pinned to a release in the attested list of
# `OpenCodeSessionSchema::from_version_output`. The installer only serves 1.x.
RUN curl -fsSL https://opencode.ai/install | bash -s -- --version 1.18.35
ENV PATH="/root/.opencode/bin:${PATH}"
# Without this OpenCode updates itself at startup, past the pinned release.
ENV OPENCODE_DISABLE_AUTOUPDATE=1

# Install Hermes (NousResearch/hermes-agent)
# --skip-setup avoids the interactive wizard; the FHS-style root install
# places `hermes` at /usr/local/bin and leaves config under /root/.hermes.
RUN curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh \
    | bash -s -- --skip-setup

# Install Codex CLI (OpenAI)
RUN npm install -g @openai/codex

# Install Gemini CLI (Google)
RUN npm install -g @google/gemini-cli

# Install Antigravity CLI (Google)
RUN curl -fsSL https://antigravity.google/cli/install.sh | bash

# Install Mistral Vibe
RUN curl -LsSf https://mistral.ai/vibe/install.sh | bash
ENV PATH="/root/.vibe/bin:${PATH}"

# Install Cursor CLI
RUN curl -fsSL https://cursor.com/install | bash

# Install Copilot CLI (GitHub)
RUN npm install -g @github/copilot

# Install Pi (pi.dev). The pi-acp adapter (installed below alongside other
# structured view ACP adapters) shells out to the `pi` binary that this package
# provides, so the two packages are paired.
RUN npm install -g @earendil-works/pi-coding-agent

# Install Kiro CLI (AWS)
RUN curl -fsSL https://cli.kiro.dev/install | bash

# Install Qwen Code (Alibaba / QwenLM)
RUN npm install -g @qwen-code/qwen-code

# Install Kimi Code (Moonshot AI). Ships its own native ACP server
# (`kimi acp`), so no separate adapter is needed below. Install to
# /usr/local (binary at /usr/local/bin/kimi) rather than the default
# ~/.kimi-code/bin: the aoe sandbox bind-mounts the host's ~/.kimi-code
# config over /root/.kimi-code, which would otherwise shadow the binary.
RUN curl -fsSL https://code.kimi.com/kimi-code/install.sh \
    | KIMI_INSTALL_DIR=/usr/local KIMI_NO_MODIFY_PATH=1 bash

# Install native Prime Agent. The installer verifies the release tarball and
# places its binary in ~/.local/bin, already on PATH above. The configuration
# mount at /root/.prime/agent does not shadow the installation.
RUN curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh \
        -o /tmp/install-prime-agent.sh \
    && sh /tmp/install-prime-agent.sh \
    && command -v prime-agent \
    && rm /tmp/install-prime-agent.sh

# ACP adapters for structured view, installed from aoe's pinned lockfiles (the
# `adapters` build context is acp-worker/adapters). The runner `docker exec`s
# them by bare name. Native adapters come with their CLIs above.
COPY --from=adapters claude-agent-acp/package.json claude-agent-acp/package-lock.json /opt/aoe-acp-adapters/claude-agent-acp/
COPY --from=adapters codex-acp/package.json codex-acp/package-lock.json /opt/aoe-acp-adapters/codex-acp/
COPY --from=adapters pi-acp/package.json pi-acp/package-lock.json /opt/aoe-acp-adapters/pi-acp/
RUN for a in claude-agent-acp codex-acp pi-acp; do \
        (cd /opt/aoe-acp-adapters/$a && npm ci --no-audit --no-fund) \
        && ln -s /opt/aoe-acp-adapters/$a/node_modules/.bin/$a /usr/local/bin/$a \
        || exit 1; \
    done

# Create directories for credential mounts
RUN mkdir -p /root/.claude \
    /root/.config/opencode \
    /root/.local/share/opencode \
    /root/.hermes \
    /root/.vibe \
    /root/.codex \
    /root/.gemini \
    /root/.gemini/antigravity-cli \
    /root/.cursor \
    /root/.copilot \
    /root/.pi \
    /root/.omp \
    /root/.factory \
    /root/.kiro \
    /root/.qwen \
    /root/.kimi-code \
    /root/.prime/agent \
    /root/.ssh

# Allow Claude Code to use --dangerously-skip-permissions as root
ENV IS_SANDBOX=1

# Set working directory
WORKDIR /workspace

# Default command - keep container running for docker exec
CMD ["sleep", "infinity"]
