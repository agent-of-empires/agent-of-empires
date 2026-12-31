import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

import { isolateEnv, pinnedVars, type IsolatedPaths } from "./isolatedEnv";

const HOME = "/tmp/aoe-pw-w0-p0-test";
const HOST = "/host/dev";
const PATHS: IsolatedPaths = {
  home: HOME,
  xdgConfig: join(HOME, "config"),
  xdgData: join(HOME, "share"),
  tmp: join(HOME, "tmp"),
  tmuxTmp: join(HOME, "tmux"),
};

// Host state under names without path suffixes.
const NON_SUFFIX_HOST_STATE: Record<string, string> = {
  AGENT_OF_EMPIRES_DEBUG: "1",
  AGENT_OF_EMPIRES_PROFILE: "work",
  DBUS_SESSION_BUS_ADDRESS: `unix:path=${HOST}/systemd/bus`,
  INVOCATION_ID: "host-invocation",
  AOE_ACP_AGENT_ENV: '[["ANTHROPIC_API_KEY","host-key"]]',
  AOE_ACP_NODE: `${HOST}/.nvm/versions/node/v22.0.0/bin/node`,
  AOE_CAPTURED_SESSION_ID: "host-captured",
  AOE_CITYHALL_BUNDLE_TOKEN: "host-bundle-token",
  AOE_CITYHALL_BUNDLE_URL: "https://host.invalid/bundle",
  AOE_CITYHALL_MODE: "1",
  AOE_DEFER_SANDBOX_MIGRATION: "1",
  AOE_DAEMON_PASSPHRASE: "host-passphrase",
  AOE_DAEMON_TOKEN: "host-token",
  AOE_DAEMON_URL: "http://a-real-daemon.internal:8080",
  AOE_DASHBOARD_URL: "https://host.invalid/dashboard",
  AOE_NO_AUTOSTART: "1",
  AOE_E2E_INPUT_BARRIER: `${HOST}/input-barrier`,
  AOE_E2E_RUNTIME_STATE: `${HOST}/runtime-state`,
  AOE_E2E_ADAPTER_FRAMES_FILE: `${HOST}/adapter-frames`,
  AOE_E2E_PARTIAL_FRAME_FILE: `${HOST}/partial-frame`,
  AOE_E2E_PROMPT_COMPLETED_FILE: `${HOST}/prompt-completed`,
  AOE_E2E_STORAGE_LOCK_CONTENDED: `${HOST}/lock-contended`,
  AOE_E2E_FAKE_AGENT: "1",
  AOE_TEST_PASSPHRASE_BOUNDARY: `${HOST}/passphrase-boundary.sock`,
  AOE_TEST_PASSPHRASE_BOUNDARY_BYTE: "1",
  AOE_PROJECT_FIFO_TEST_CHILD: "host-test-child",
  AOE_PROJECT_FIFO_TEST_ENTERED: `${HOST}/fifo-test-entered`,
  AOE_HOOK_ATOMIC_UMASK_CHILD_BASE: `${HOST}/hook-umask-fixture`,
  AOE_PRIME_CENSUS_CHILD: "1",
  AOE_RUNNER_EXPIRY_CHILD: "host-test-child",
  AOE_TEST_ACP_RUNNER_EXE: `${HOST}/host-aoe-runner`,
  AOE_TUI_TEST_CHILD: "host-test-child",
  AOE_TUI_TEST_ENTERED: `${HOST}/test-entered`,
  AOE_UDS_UMASK_TEST_CHILD: "1",
  AOE_UDS_UMASK_TEST_ENTERED: `${HOST}/umask-test-entered`,
  AOE_GITHUB_CLONE_BASE: `file://${HOST}/plugins`,
  AOE_AGENT_BIN: "host-session",
  AOE_AGENT_PID: "host-session",
  AOE_AGENT_PROGRAM: "host-session",
  AOE_INSTANCE_ID: "host-session",
  AOE_OMP_CAPTURE_META: "host-meta",
  AOE_OMP_CAPTURE_READY: "1",
  AOE_OMP_LAUNCH_ID: "host-launch",
  AOE_PROXY_LAUNCH_CONFIG: `${HOST}/proxy-launch`,
  AOE_OPEN_URL_TO: `${HOST}/opened-urls.txt`,
  AOE_SERVE_INSTANCE_ID: "host-daemon",
  AOE_SERVE_PASSPHRASE: "host-secret",
  AOE_SERVE_PORT: "9999",
  AOE_SERVE_TOKEN: "host-secret",
  AOE_SESSION_SOURCE: "0f0f0f0f-0000-4000-8000-000000000000",
  AOE_TELEMETRY_ENDPOINT: "https://host.invalid/v1/telemetry",
  AOE_TMUX_SOCKET: "/tmp/tmux-1000/aoe.sock",
  AOE_UPDATE_API_BASE: "https://host.invalid/api",
  AOE_UPDATE_BASE_URL: "https://host.invalid",
  GIT_CONFIG_GLOBAL: `${HOST}/.gitconfig`,
  GIT_CONFIG_SYSTEM: `${HOST}/etc/gitconfig`,
  GIT_SSH_COMMAND: `ssh -i ${HOST}/.ssh/id_ed25519`,
  GIT_WORK_TREE: `${HOST}/repo`,
  NOTIFY_SOCKET: `${HOST}/systemd-notify.sock`,
  XPC_SERVICE_NAME: "com.example.host-job",
  TMUX: "/tmp/tmux-1000/default,4242,0",
  TMUX_PANE: "%7",
};

describe("isolateEnv", () => {
  // Agent config and database paths must remain inside the isolated HOME.
  it("leaves no inherited path pointing outside the test home", () => {
    const env = isolateEnv(
      {
        HOME: HOST,
        XDG_CONFIG_HOME: `${HOST}/.config`,
        XDG_DATA_HOME: `${HOST}/.local/share`,
        OPENCODE_DB: `${HOST}/.local/share/opencode/opencode.db`,
        CLAUDE_CONFIG_DIR: `${HOST}/.claude`,
        GIT_EXEC_PATH: `${HOST}/libexec/git-core`,
        AOE_DAEMON_URL: "http://a-real-daemon.internal:8080",
        TMPDIR: `${HOST}/tmp`,
        LANG: "en_US.UTF-8",
        XDG_RUNTIME_DIR: join(HOST, "runtime"),
        DBUS_SESSION_BUS_ADDRESS: "unix:path=/host/dev/bus",
      },
      PATHS,
    );

    for (const [name, value] of Object.entries(env)) {
      expect(`${name}=${value}`).not.toContain(HOST);
    }
    expect(env.XDG_DATA_HOME).toBe(PATHS.xdgData);
    expect(env.XDG_RUNTIME_DIR).toBe(join(HOME, "runtime"));
    expect(env.DBUS_SESSION_BUS_ADDRESS).toBe("unix:path=/dev/null");
    // Not a path, but it would point the harness's own `aoe` calls at it.
    expect(env.AOE_DAEMON_URL).toBeUndefined();
    // Not inherited as a toolchain path: git resolves the subprograms it runs
    // from it, and finds them on its own once it is gone.
    expect(env.GIT_EXEC_PATH).toBeUndefined();
    expect(env.LANG).toBe("en_US.UTF-8");
  });

  // Unsuffixed host configuration, credentials and endpoints must not survive.
  it("neutralizes host state whose name carries no path suffix", () => {
    const pinned = pinnedVars(PATHS);
    const env = isolateEnv({ HOME: HOST, ...NON_SUFFIX_HOST_STATE }, PATHS);

    for (const name of Object.keys(NON_SUFFIX_HOST_STATE)) {
      expect(env[name], `${name} reached the daemon unchanged`).toBe(pinned[name]);
    }
    expect(env.GIT_CONFIG_GLOBAL).toBe(join(HOME, ".gitconfig"));
    expect(env.GIT_CONFIG_SYSTEM).toBe("/dev/null");

    // Pinned unconditionally: an unset GIT_CONFIG_SYSTEM still leaves the
    // daemon's git reading /etc/gitconfig.
    expect(isolateEnv({}, PATHS)).toMatchObject(pinned);
  });

  it("classifies every environment variable src/ reads", () => {
    execFileSync(process.execPath, [fileURLToPath(new URL("../../scripts/check-env-isolation.mjs", import.meta.url))], {
      timeout: 30_000,
    });
  }, 30_000);
});
