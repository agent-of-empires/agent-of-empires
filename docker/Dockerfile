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

# Pin published agent releases; the image smoke checks every installed CLI.
RUN curl -fsSL https://claude.ai/install.sh | bash -s -- 2.1.358
ENV PATH="/root/.local/bin:${PATH}"

# Install Oh My Pi (OMP) using its official prebuilt-binary installer
RUN curl -fsSL https://raw.githubusercontent.com/can1357/oh-my-pi/v19.9.0/scripts/install.sh \
    | sh -s -- --binary --ref v19.9.0

# Install OpenCode, pinned to a release in the attested list of
# `OpenCodeSessionSchema::from_version_output`. From npm: the installer
# fetches package names that 1.18.35 was never published under.
RUN npm install -g opencode-ai@1.18.35
# Without this OpenCode updates itself at startup, past the pinned release.
ENV OPENCODE_DISABLE_AUTOUPDATE=1

# Install Hermes (NousResearch/hermes-agent)
# --skip-setup avoids the interactive wizard; the FHS-style root install
# places `hermes` at /usr/local/bin and leaves config under /root/.hermes.
RUN curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/v1.1.2/scripts/install.sh \
    | bash -s -- --branch v1.1.2 --skip-setup

# Install Codex CLI (OpenAI)
RUN npm install -g @openai/codex@0.180.0

# Install Gemini CLI (Google)
RUN npm install -g @google/gemini-cli@0.74.1

# The Antigravity installer only resolves latest. Pin the versioned payload and
# checksums from Google's linux_amd64/linux_arm64 release manifests instead.
RUN case "$(uname -m)" in \
      x86_64) platform=x64; archive=cli_linux_x64.tar.gz; sha=c094bc26f28e5fe1808ad9dc68362cb1e3d3baa02ddbc7431da85aee76a240887556cb34f412810cc953851b32e5cb9667013795d574b1bcfbb637c89f49c96a ;; \
      aarch64) platform=arm; archive=cli_linux_arm64.tar.gz; sha=cadbc20a94043e7fd7d0c5441bdb98f8545171e8f9aa4f6cd68656278e12d6a9b1853928e26e334133bd6f0ecf25aaa74622f2f76960ee92f308c342e648e900 ;; \
      *) exit 1 ;; \
    esac \
    && curl -fsSL "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.6-5246849309868032/linux-${platform}/${archive}" -o /tmp/agy.tar.gz \
    && echo "$sha  /tmp/agy.tar.gz" | sha512sum -c - \
    && tar -xzf /tmp/agy.tar.gz -C /tmp antigravity \
    && install /tmp/antigravity /root/.local/bin/agy \
    && rm /tmp/agy.tar.gz /tmp/antigravity

# Vibe's installer has no version switch. Use its documented uv tool install.
RUN curl -LsSf https://astral.sh/uv/0.14.0/install.sh | sh \
    && /root/.local/bin/uv tool install --python 3.13 mistral-vibe==3.2.9

# Cursor's installer embeds a moving release. Use its versioned archive layout.
RUN case "$(uname -m)" in \
      x86_64) arch=x64; sha=64a6693919b85003f8af5da9485cd2e6ab1c1ded45f8ba72fa29eee65bebcf56 ;; \
      aarch64) arch=arm64; sha=6fb4e18801d175ed286fbcaf8fe184f0817ecb9bc39ed621e50eb335be82aa38 ;; \
      *) exit 1 ;; \
    esac \
    && curl -fsSL "https://downloads.cursor.com/lab/2026.12.29-c9d2c23/linux/${arch}/agent-cli-package.tar.gz" -o /tmp/cursor.tar.gz \
    && echo "$sha  /tmp/cursor.tar.gz" | sha256sum -c - \
    && dir=/root/.local/share/cursor-agent/versions/2026.12.29-c9d2c23 \
    && mkdir -p "$dir" \
    && tar -xzf /tmp/cursor.tar.gz -C "$dir" --strip-components=1 \
    && ln -s "$dir/cursor-agent" /root/.local/bin/cursor-agent \
    && ln -s "$dir/cursor-agent" /root/.local/bin/agent \
    && rm /tmp/cursor.tar.gz

# Install Copilot CLI (GitHub)
RUN npm install -g @github/copilot@1.0.129

# Install Pi (pi.dev). The pi-acp adapter (installed below alongside other
# structured view ACP adapters) shells out to the `pi` binary that this package
# provides, so the two packages are paired.
RUN npm install -g @earendil-works/pi-coding-agent@1.12.0

# Install Kiro CLI (AWS)
RUN curl -fsSL https://cli.kiro.dev/install | bash -s -- --version 3.14.0 --no-modify-path

# Install Qwen Code (Alibaba / QwenLM)
RUN npm install -g @qwen-code/qwen-code@0.35.0

# Install Kimi Code (Moonshot AI). Ships its own native ACP server
# (`kimi acp`), so no separate adapter is needed below. Install to
# /usr/local (binary at /usr/local/bin/kimi) rather than the default
# ~/.kimi-code/bin: the aoe sandbox bind-mounts the host's ~/.kimi-code
# config over /root/.kimi-code, which would otherwise shadow the binary.
RUN curl -fsSL https://code.kimi.com/kimi-code/install.sh \
    | KIMI_VERSION=2.12.0 KIMI_INSTALL_DIR=/usr/local KIMI_NO_MODIFY_PATH=1 bash

# Install native Prime Agent. The installer verifies the release tarball and
# places its binary in ~/.local/bin, already on PATH above. The configuration
# mount at /root/.prime/agent does not shadow the installation.
RUN curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh \
        -o /tmp/install-prime-agent.sh \
    && PRIME_AGENT_VERSION=0.10.10 sh /tmp/install-prime-agent.sh \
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
