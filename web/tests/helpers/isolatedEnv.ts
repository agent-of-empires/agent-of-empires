// Keep daemon subprocesses and private test controls inside the fixture namespace.

import { join } from "node:path";

export interface IsolatedPaths {
  home: string;
  xdgConfig: string;
  xdgData: string;
  tmp: string;
  tmuxTmp: string;
}

/** Shape of a variable naming a path: `CODEX_HOME`, `OPENCODE_DB`, `PI_CONFIG_DIR`. */
const PATH_VAR = /^[A-Z][A-Z0-9_]*_(HOME|DIR|DB|PATH|CREDENTIALS)$/;

/** All of git's namespace is host state, mostly without a path suffix, so drop it by prefix. */
const GIT_VAR = /^GIT_/;

/** Host state read under names the rules above cannot see. */
export const HOST_STATE_VARS = new Set([
  // Raises logging to debug when AOE_LOG_LEVEL is unset.
  "AGENT_OF_EMPIRES_DEBUG",
  // Moves the profile dir and config.
  "AGENT_OF_EMPIRES_PROFILE",
  "AOE_ACP_ADAPTERS_DIR", // host-built adapters that would replace aoe's pinned ones
  "AOE_ACP_AGENT_ENV", // the daemon -> runner env carrier, decoded into agents
  "AOE_ACP_NODE", // an arbitrary host Node executable for the ACP runner
  "AOE_CITYHALL_MODE", // serves the daemon as a client of a host CityHall
  // Would skip the v027 sandbox store migration.
  "AOE_DEFER_SANDBOX_MIGRATION",
  // Fetched and applied on boot; unreachable aborts the daemon.
  "AOE_CITYHALL_BUNDLE_TOKEN",
  "AOE_CITYHALL_BUNDLE_URL",
  // Discovery must not prefer a host endpoint over the private daemon.
  "AOE_DAEMON_TOKEN",
  "AOE_DAEMON_URL",
  // Browser origin used to resolve plugin-relative links. A host value would
  // point the private daemon's own navigation at a host dashboard.
  "AOE_DASHBOARD_URL",
  // A host passphrase would let discovery log in against a host daemon's
  // session store instead of the private one the harness spawned.
  "AOE_DAEMON_PASSPHRASE",
  // A host opt-out would make the harness's CLI calls fail instead of starting
  // the private daemon.
  "AOE_NO_AUTOSTART",
  // Private fixture files and subprocess controls cannot come from the host.
  "AOE_E2E_INPUT_BARRIER",
  "AOE_E2E_RUNTIME_STATE",
  "AOE_E2E_ADAPTER_FRAMES_FILE",
  "AOE_E2E_PARTIAL_FRAME_FILE",
  "AOE_E2E_PROMPT_COMPLETED_FILE",
  "AOE_E2E_STORAGE_LOCK_CONTENDED",
  "AOE_E2E_FAKE_AGENT", // a debug daemon would offer the Fake Agent; spawnAoeServe sets it
  // A debug CLI's terminal passphrase prompt would connect to a host socket and pause.
  "AOE_TEST_PASSPHRASE_BOUNDARY",
  "AOE_TEST_PASSPHRASE_BOUNDARY_BYTE",
  "AOE_PROJECT_FIFO_TEST_CHILD",
  "AOE_PROJECT_FIFO_TEST_ENTERED",
  "AOE_HOOK_ATOMIC_UMASK_CHILD_BASE",
  "AOE_PRIME_CENSUS_CHILD",
  "AOE_PRIME_CENSUS_READY",
  "AOE_RUNNER_EXPIRY_CHILD",
  "AOE_TEST_ACP_RUNNER_EXE",
  "AOE_TUI_TEST_CHILD",
  "AOE_TUI_TEST_ENTERED",
  "AOE_UDS_UMASK_TEST_CHILD",
  "AOE_UDS_UMASK_TEST_ENTERED",
  "AOE_VT_BRIDGE_TEST_SOCKET",
  "AOE_GITHUB_CLONE_BASE", // redirects plugin clones at a host path or tree
  // Set by aoe for the sandbox MCP forwarder it spawns (a credential
  // reference plus the session it belongs to); a host value could only
  // smuggle a credential or session into a spec.
  "AOE_PLUGIN_MCP_SESSION",
  "AOE_PLUGIN_MCP_TOKEN",
  "AOE_OPEN_URL_TO", // appends every URL the TUI opens to a host file
  "AOE_SERVE_INSTANCE_ID", // identifies a host daemon process as this one
  "AOE_SERVE_PASSPHRASE", // host credential for the daemon's own auth
  "AOE_SERVE_PORT", // would move the private daemon off the port the harness probes
  "AOE_SERVE_TOKEN", // would replace the fixture's Daemon credential
  // Names one launch's publication. The launch routes its own value into the
  // pane, so a host shell exporting it would only make a hook or an
  // `extract-session-id` call read a launch that is not this run's.
  "AOE_SESSION_SOURCE",
  // Host endpoints for the daemon's outbound calls.
  "AOE_TELEMETRY_ENDPOINT",
  "AOE_UPDATE_API_BASE",
  "AOE_UPDATE_BASE_URL",
  // The session the runner was launched from, and its agent process and capture markers.
  "AOE_AGENT_BIN",
  "AOE_AGENT_PID",
  "AOE_AGENT_PROGRAM",
  "AOE_CAPTURED_SESSION_ID",
  "AOE_INSTANCE_ID",
  "AOE_OMP_CAPTURE_META",
  "AOE_OMP_CAPTURE_READY",
  "AOE_OMP_LAUNCH_ID",
  "AOE_PROXY_LAUNCH_CONFIG", // names a host proxy launch config the runner would hand its agent
  "TMUX",
  "TMUX_PANE",
  "DBUS_SESSION_BUS_ADDRESS",
  "INVOCATION_ID",
  "NOTIFY_SOCKET", // the host service manager's notification endpoint
  "XPC_SERVICE_NAME", // names a host launchd job, which keeps `aoe serve` in the foreground
  // Re-pinned to the private socket by spawnAoeServe.
  "DBUS_SESSION_BUS_ADDRESS",
  "AOE_TMUX_SOCKET",
]);

/** Kept path variables name toolchain and system locations, never host sockets. */
export const INHERITED_PATH_VARS = new Set([
  "CARGO_HOME",
  "DYLD_FALLBACK_LIBRARY_PATH",
  "DYLD_LIBRARY_PATH",
  "LD_LIBRARY_PATH",
  "RUSTUP_HOME",
  "SSL_CERT_DIR",
]);

/** Pinned rather than dropped, since git falls back to /etc/gitconfig and $HOME/.gitconfig, and the update check to
 *  GitHub; keeps daemon writes in the test home. */
export function pinnedVars(paths: IsolatedPaths): Record<string, string> {
  return {
    GIT_CONFIG_GLOBAL: join(paths.home, ".gitconfig"),
    GIT_CONFIG_SYSTEM: "/dev/null",
    XDG_RUNTIME_DIR: join(paths.home, "runtime"),
    DBUS_SESSION_BUS_ADDRESS: "unix:path=/dev/null",
    // Unreachable, so a newer release on GitHub can't show the update banner and move the page mid-test.
    AOE_UPDATE_API_BASE: "http://127.0.0.1:1",
  };
}

/** `parentEnv` with owned bases redirected into the test HOME and other path overrides dropped. */
export function isolateEnv(parentEnv: NodeJS.ProcessEnv, paths: IsolatedPaths): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  for (const [name, value] of Object.entries(parentEnv)) {
    if (INHERITED_PATH_VARS.has(name)) {
      env[name] = value;
      continue;
    }
    if (HOST_STATE_VARS.has(name)) continue;
    if (PATH_VAR.test(name) || GIT_VAR.test(name)) continue;
    env[name] = value;
  }
  return {
    ...env,
    HOME: paths.home,
    XDG_CONFIG_HOME: paths.xdgConfig,
    XDG_DATA_HOME: paths.xdgData,
    TMPDIR: paths.tmp,
    TMUX_TMPDIR: paths.tmuxTmp,
    ...pinnedVars(paths),
  };
}
