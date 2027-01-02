import { useCallback, useEffect, useRef, useState } from "react";
import {
  fetchMcpServers,
  resolveMcpConflict,
  keepMcpServer,
  dropMcpServer,
  createMcpServer,
  updateMcpServer,
  deleteMcpServer,
  fetchMcpLogins,
  type McpLoginSummary,
  type McpServerInput,
  type McpServersResponse,
  type McpResolveResult,
  type McpServerView,
  type McpConflictView,
  type McpGlobalEntry,
  type McpToggleList,
  type McpToggleRow,
} from "../lib/api";
import {
  BACKDROP,
  BUTTON_GHOST,
  BUTTON_PRIMARY,
  BUTTON_SECONDARY,
  CARD,
  DIALOG,
  SECTION_DESCRIPTION,
} from "../lib/surfaces";
import { ProvenanceBadge } from "./ProvenanceBadge";
import { BUTTON_DANGER_GHOST_SM, BUTTON_PRIMARY_SM, BUTTON_SECONDARY_SM, ROWS } from "../lib/surfaces";
import { Notice, PanelMessage } from "./panelParts";
import { McpServerForm } from "./McpServerForm";
import { SettingsGroup } from "./settings/SettingsGroup";
import { McpToggleChoices, McpToggleNotices, McpToggleState, McpUnlistedToggles } from "./McpToggles";
import { McpLoginState } from "./McpLogin";
import { useMcpToggles } from "../hooks/useMcpToggles";
import { loginFor, showsLoginState } from "../lib/mcpLogin";

const GLOBAL_SCOPE = { layer: "global" } as const;
const SETTLE_MS = 1500;
const SETTLE_TRIES = 5;

/** One-line redacted connection detail: command/args or url, plus secret NAMES. */
function detail(s: McpServerView): string {
  let base = s.command ? `${s.command}${s.args && s.args.length ? " " + s.args.join(" ") : ""}` : (s.url ?? "");
  const tags: string[] = [];
  if (s.envNames && s.envNames.length) tags.push(`env: ${s.envNames.join(", ")}`);
  if (s.headerNames && s.headerNames.length) tags.push(`headers: ${s.headerNames.join(", ")}`);
  if (tags.length) base += `  [${tags.join("; ")}]`;
  return base;
}

const ownsToggle = (provenance: string) => provenance === "global" || provenance.startsWith("profile:");

function ServerRow({
  s,
  off,
  busy,
  toggle,
  ownToggle,
  locked,
  onToggle,
  onEdit,
  onDelete,
  children,
}: {
  s: McpServerView;
  off: boolean;
  busy: boolean;
  toggle?: McpToggleRow;
  ownToggle?: McpToggleRow;
  locked: boolean;
  onToggle?: (enabled: boolean | null) => void;
  onEdit?: () => void;
  onDelete?: () => void;
  children?: React.ReactNode;
}) {
  return (
    <div data-testid="mcp-server-row" data-mcp-key={toggle && onToggle ? toggle.key : undefined} className="py-3">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-[15px] md:text-sm font-medium text-text-primary">{s.name}</span>
        <span className="font-mono text-[11px] md:text-meta text-text-muted">({s.transport})</span>
        <ProvenanceBadge label={s.provenance} />
        {off && <ProvenanceBadge label="Off" tone="primary" />}
        {((toggle && onToggle) || (onEdit && onDelete)) && (
          <span className="ml-auto flex items-center gap-1">
            {toggle && onToggle && (
              <McpToggleChoices row={ownToggle ?? toggle} layer="global" busy={busy || locked} onPick={onToggle} />
            )}
            {onEdit && onDelete && (
              <>
                <button
                  type="button"
                  disabled={busy}
                  onClick={onEdit}
                  aria-label={`edit ${s.name}`}
                  className={BUTTON_SECONDARY_SM}
                >
                  Edit
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={onDelete}
                  aria-label={`delete ${s.name}`}
                  className={BUTTON_DANGER_GHOST_SM}
                >
                  Delete
                </button>
              </>
            )}
          </span>
        )}
      </div>
      <p className="mt-0.5 break-all font-mono text-[12px] md:text-meta text-text-secondary">{detail(s)}</p>
      {s.shadowed && s.shadowed.length > 0 && (
        <p className="mt-0.5 text-meta text-text-secondary">shadows: {s.shadowed.join(", ")}</p>
      )}
      {toggle && (
        <div className="mt-0.5">
          <McpToggleState row={toggle} layer="global" />
        </div>
      )}
      {children}
    </div>
  );
}

const keepRefused = (entry?: McpGlobalEntry | null) => entry === "differs" || entry === "bundle";

function globalSentence(name: string, entry: McpGlobalEntry): string {
  const wins = "Sessions can use that one unless it is switched off.";
  if (entry === "same") return `A global server named "${name}" already matches the AoE version. ${wins}`;
  if (entry === "bundle") {
    return `The CityHall config bundle owns a global server named "${name}", so AoE cannot save this one. ${wins}`;
  }
  return `A global server named "${name}" has different settings, so AoE cannot save this one until you remove it. ${wins}`;
}

function shadowSentence(name: string, layer: string): string {
  if (layer === "project-local") {
    return `The project in the Daemon's working folder also has a server named "${name}" in its .mcp.json. Sessions in that project use that one.`;
  }
  const profile = layer.replace("profile:", "");
  return `The "${profile}" profile also has a server named "${name}". Sessions under that profile use it unless their project defines the same name or it is switched off for them.`;
}

function ConflictModal({
  conflict,
  busy,
  onResolve,
  onClose,
}: {
  conflict: McpConflictView;
  busy: boolean;
  onResolve: (winner: "aoe" | "native") => void;
  onClose: () => void;
}) {
  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={`Resolve MCP conflict for ${conflict.name}`}
      className={`fixed inset-0 ${BACKDROP} flex items-center justify-center z-50 animate-fade-in`}
    >
      <div className={`${DIALOG} p-5 w-[min(36rem,90vw)]`}>
        <h3 className="text-[15px] font-semibold text-text-primary mb-2">
          Conflict: <span className="font-mono">{conflict.name}</span>
        </h3>
        <p className="text-[13px] md:text-body leading-normal text-text-secondary mb-3">
          This server's definition in the agent's native config changed since AoE last saw it. Accept native records the
          new definition as seen.{" "}
          {!keepRefused(conflict.globalEntry) &&
            "Keep AoE version does the same and saves the old one to the global mcp.json. "}
          AoE never writes to the native config. A profile or project definition with the same name can still win in a
          Session.
        </p>
        {conflict.globalEntry && (
          <p className="text-[13px] md:text-body leading-normal text-text-primary mb-3">
            {globalSentence(conflict.name, conflict.globalEntry)}
          </p>
        )}
        {conflict.shadowedBy && conflict.shadowedBy !== "global" && (
          <p className="text-[13px] md:text-body leading-normal text-text-primary mb-3">
            {shadowSentence(conflict.name, conflict.shadowedBy)}
          </p>
        )}
        <div className="space-y-2 mb-4">
          <div>
            <span className="text-meta text-text-secondary">AoE (last seen):</span>
            <p className="break-all font-mono text-[12px] md:text-meta text-text-primary">{conflict.previous}</p>
          </div>
          <div>
            <span className="text-meta text-text-secondary">native (now):</span>
            <p className="break-all font-mono text-[12px] md:text-meta text-text-primary">{conflict.current}</p>
          </div>
        </div>
        <div className="flex justify-end gap-2">
          <button type="button" disabled={busy} onClick={onClose} className={BUTTON_GHOST}>
            Cancel
          </button>
          <button type="button" disabled={busy} onClick={() => onResolve("native")} className={BUTTON_SECONDARY}>
            Accept native
          </button>
          <button
            type="button"
            disabled={busy || keepRefused(conflict.globalEntry)}
            onClick={() => onResolve("aoe")}
            className={BUTTON_PRIMARY}
          >
            Keep AoE version
          </button>
        </div>
      </div>
    </div>
  );
}

export function McpServers({ readOnly = false }: { readOnly?: boolean } = {}) {
  const [data, setData] = useState<McpServersResponse | null>(null);
  const [error, setError] = useState(false);
  const [active, setActive] = useState<(McpConflictView & { store: string }) | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [form, setForm] = useState<{ server?: McpServerView } | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [logins, setLogins] = useState<McpLoginSummary[]>([]);
  const latestLoad = useRef(0);
  const toggles = useMcpToggles(
    GLOBAL_SCOPE,
    data?.profile ? { layer: "profile", profile: data.profile } : GLOBAL_SCOPE,
  );

  const own = useMcpToggles(GLOBAL_SCOPE, GLOBAL_SCOPE, !data?.profile);
  const ownList = data?.profile ? own.list : toggles.list;
  const ownListRef = useRef<McpToggleList | null>(ownList);
  const globalLocked = !!data?.profile && own.list === null;
  const refocus = useRef<{
    key: string;
    waitingForServers: boolean;
    prevOwnList: McpToggleList | null;
  } | null>(null);
  const [refocusReady, setRefocusReady] = useState<object | null>(null);

  const { reload: reloadToggles } = toggles;
  const { reload: reloadOwn } = own;

  const loadServers = useCallback(async (refresh: boolean | string = false) => {
    const request = ++latestLoad.current;
    const loginsDone = fetchMcpLogins().then((loginList) => {
      if (request === latestLoad.current) setLogins(loginList ?? []);
    });
    const result = await fetchMcpServers(undefined, refresh);
    if (request === latestLoad.current) {
      const pending = refocus.current;
      if (result === null) {
        setError(true);
        if (pending?.waitingForServers) refocus.current = null;
      } else {
        setError(false);
        setData(result);
        if (pending?.waitingForServers) setRefocusReady(pending);
      }
    }
    await loginsDone;
  }, []);

  useEffect(() => {
    const first = setTimeout(loadServers, 0);
    return () => clearTimeout(first);
  }, [loadServers]);

  const load = useCallback(
    async (refresh: boolean | string = false) => {
      reloadToggles();
      reloadOwn();
      await loadServers(refresh);
    },
    [reloadToggles, reloadOwn, loadServers],
  );

  const [settling, setSettling] = useState(0);
  const checking = [...(data?.effective ?? []), ...(data?.disabled ?? [])].some(
    (s) => s.loginSupportReason === "pending",
  );
  useEffect(() => {
    if (!checking || settling >= SETTLE_TRIES) return;
    const timer = setTimeout(() => {
      setSettling((tries) => tries + 1);
      void load();
    }, SETTLE_MS);
    return () => clearTimeout(timer);
  }, [checking, settling, load]);

  const agent = data?.agent ?? "";
  const nativeStore = data?.nativeStore ?? "";

  useEffect(() => {
    ownListRef.current = ownList;
  }, [ownList]);

  const onToggle = async (key: string, enabled: boolean | null) => {
    const pending = { key, waitingForServers: false, prevOwnList: ownListRef.current };
    refocus.current = pending;
    await toggles.pick(key, enabled);
    if (refocus.current === pending) {
      pending.prevOwnList = ownListRef.current;
      pending.waitingForServers = true;
    }
    reloadOwn();
    await loadServers();
  };

  useEffect(() => {
    const cancel = (event: FocusEvent) => {
      if (refocus.current === null) return;
      const target = event.target;
      if (target instanceof HTMLElement && target !== document.body) {
        refocus.current = null;
      }
    };
    document.addEventListener("focusin", cancel);
    return () => document.removeEventListener("focusin", cancel);
  }, []);

  useEffect(() => {
    const pending = refocus.current;
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (pending === null || toggles.busy || refocusReady !== pending || ownList === pending.prevOwnList) return;
    refocus.current = null;
    const active = document.activeElement;
    if (active && active !== document.body) return;
    const row = Array.from(document.querySelectorAll<HTMLElement>("[data-mcp-key]")).find(
      (el) => el.dataset.mcpKey === pending.key,
    );
    row?.querySelector<HTMLElement>("[aria-pressed=true]")?.focus();
  }, [ownList, toggles.busy, refocusReady]);

  const rowFor = (list: McpToggleList | null, s: McpServerView) =>
    ownsToggle(s.provenance)
      ? list?.rows.find((row) => row.key === s.name && row.plugin_id === null && !row.unknown)
      : undefined;

  const settleDrift = async (action: string, name: string, result: McpResolveResult) => {
    setBusy(false);
    // The passphrase prompt is up and nothing changed, so leave the surface as it is.
    if (result === "elevation") return;
    if (result === "stale") {
      setNotice(`"${name}" changed since this list was loaded. Nothing was applied. Check the refreshed list.`);
    } else if (result === "error") {
      setNotice(`Could not ${action} "${name}".`);
    } else if (typeof result === "object") {
      setNotice(result.refused);
    } else {
      setNotice(null);
    }
    await load();
  };

  const onResolve = async (winner: "aoe" | "native") => {
    if (!active) return;
    setBusy(true);
    const result = await resolveMcpConflict(active.name, active.agent, active.store, winner, active.fingerprint);
    // On an elevation refusal the dialog stays, so the choice can be made again.
    if (result !== "elevation") setActive(null);
    await settleDrift("resolve", active.name, result);
  };

  const onKeep = async (name: string) => {
    setBusy(true);
    await settleDrift("keep", name, await keepMcpServer(name, agent, nativeStore));
  };

  const onDrop = async (name: string) => {
    setBusy(true);
    await settleDrift("drop", name, await dropMcpServer(name, agent, nativeStore));
  };

  const onSave = async (name: string, input: McpServerInput) => {
    setBusy(true);
    const result = form?.server ? await updateMcpServer(name, input) : await createMcpServer(name, input);
    setBusy(false);
    if (!result.ok) {
      setFormError(result.error ?? "Could not save the server.");
      return;
    }
    setForm(null);
    setFormError(null);
    setNotice(null);
    await load();
  };

  const onDelete = async (name: string) => {
    if (!window.confirm(`Delete MCP server "${name}"?`)) return;
    setBusy(true);
    const result = await deleteMcpServer(name);
    setBusy(false);
    setNotice(result.ok ? null : (result.error ?? `Could not delete "${name}".`));
    await load();
  };

  if (data === null || error) {
    return (
      <div className="space-y-6">
        <div>
          <PanelMessage tone={error ? "error" : "dim"} className="px-1">
            {error ? "Could not load MCP servers" : "Loading..."}
          </PanelMessage>
        </div>
        {error && (
          <>
            {toggles.notice && (
              <PanelMessage tone="warning" role="status" className="px-1 mb-2">
                {toggles.notice}
              </PanelMessage>
            )}
            <McpToggleNotices toggles={toggles} />
            <McpUnlistedToggles
              toggles={{ ...toggles, busy: toggles.busy || globalLocked, pick: onToggle }}
              own={ownList}
              readOnly={readOnly}
            />
          </>
        )}
      </div>
    );
  }

  const servers = [
    ...data.effective.map((s) => ({ s, off: false })),
    ...data.disabled.map((s) => ({ s, off: true })),
  ].map((entry) => ({
    ...entry,
    toggle: rowFor(toggles.list, entry.s),
    ownToggle: rowFor(ownList, entry.s),
  }));

  return (
    <div data-testid="mcp-panel" className="space-y-6">
      <div>
        {/* No heading: the page title already names it. */}
        <p className={`${SECTION_DESCRIPTION} mb-2.5`}>
          Servers AoE found for <span className="font-mono">{agent}</span>, with provenance. Codex loads its own servers
          itself, so a listed one may be missing in a session that uses another config. Values are redacted; only env
          and header names are shown.
        </p>

        {[notice, toggles.notice].map(
          (message, i) =>
            message && (
              <PanelMessage key={i} tone="warning" role="status" className="px-1 mb-2">
                {message}
              </PanelMessage>
            ),
        )}

        <McpToggleNotices toggles={toggles} />

        {globalLocked && own.failed && (
          <PanelMessage tone="error" role="alert" testId="mcp-own-toggles-failed" className="px-1 mb-2">
            Could not load the global toggle choices, so they are locked.{" "}
            <button type="button" onClick={reloadOwn} className="underline cursor-pointer">
              Retry
            </button>
          </PanelMessage>
        )}

        {data.nativePluginFailed ? (
          <PanelMessage tone="warning" className="px-1 mb-2">
            {agent}&apos;s own MCP servers are not shown because the plugin that reads them failed. Reload the page to
            try again. If it keeps failing, disable the {data.nativePluginFailed} plugin and enable it again.
          </PanelMessage>
        ) : (
          data.driftPaused && (
            <PanelMessage tone="warning" className="px-1 mb-2">
              Some of {agent}&apos;s own MCP servers could not be read, so they may be missing here. Drift detection is
              paused.
            </PanelMessage>
          )
        )}

        {data.conflicts.length > 0 && (
          <Notice tone="error" title="Conflicts" testId="mcp-conflicts" className="mb-3">
            <div className="divide-y divide-status-error/20">
              {data.conflicts.map((c) => (
                <div key={c.name} className="flex items-center justify-between gap-3 py-1.5">
                  <span className="font-mono text-text-primary">{c.name}</span>
                  {!readOnly && (
                    <button
                      type="button"
                      onClick={() => setActive({ ...c, store: data.nativeStore })}
                      aria-label={`resolve ${c.name}`}
                      className={BUTTON_SECONDARY_SM}
                    >
                      Resolve
                    </button>
                  )}
                </div>
              ))}
            </div>
          </Notice>
        )}

        {data.effective.length === 0 && data.disabled.length === 0 ? (
          <div className={`${CARD} py-3`}>
            <PanelMessage>No servers found.</PanelMessage>
          </div>
        ) : (
          <div className={`${CARD} ${ROWS}`}>
            {servers.map(({ s, off, toggle, ownToggle }) => {
              const owned = !readOnly && s.provenance === "global";
              return (
                <ServerRow
                  key={`${s.provenance}\0${s.name}`}
                  s={s}
                  off={off}
                  busy={busy || toggles.busy}
                  toggle={toggle}
                  ownToggle={ownToggle}
                  locked={globalLocked}
                  onToggle={toggle && !readOnly ? (enabled) => void onToggle(toggle.key, enabled) : undefined}
                  onEdit={
                    owned
                      ? () => {
                          setFormError(null);
                          setForm({ server: s });
                        }
                      : undefined
                  }
                  onDelete={owned ? () => onDelete(s.name) : undefined}
                >
                  {showsLoginState(s) && (
                    <McpLoginState
                      server={s}
                      login={loginFor(s, logins)}
                      readOnly={readOnly}
                      onChanged={() => void load()}
                      onRecheck={() => load(s.loginId ?? true)}
                    />
                  )}
                </ServerRow>
              );
            })}
          </div>
        )}

        {!readOnly && (
          <button
            type="button"
            onClick={() => {
              setFormError(null);
              setForm({});
            }}
            className={`mt-3 ${BUTTON_PRIMARY}`}
          >
            Add server
          </button>
        )}
      </div>

      <McpUnlistedToggles
        toggles={{ ...toggles, busy: toggles.busy || globalLocked, pick: onToggle }}
        own={ownList}
        readOnly={readOnly}
      />

      {data.keptOnRemoval.length > 0 && (
        <SettingsGroup
          title="Kept after removal from the native config"
          description="AoE recorded these servers before they left the native config, and does not forward those copies. Keep saves a copy to the global mcp.json unless another global server blocks it; Drop discards it. A profile or project definition with the same name can still win in a Session."
          testId="mcp-kept"
        >
          <div className={`${CARD} ${ROWS}`}>
            {data.keptOnRemoval.map((s) => (
              <div key={s.name} className="flex items-center justify-between gap-3 py-3">
                <div className="min-w-0">
                  <span className="text-[15px] md:text-sm text-text-primary">{s.name}</span>
                  <p className="mt-0.5 break-all font-mono text-[12px] md:text-meta text-text-secondary">{detail(s)}</p>
                  {keepRefused(s.globalEntry) && (
                    <p className="mt-0.5 text-meta text-text-secondary">{globalSentence(s.name, s.globalEntry!)}</p>
                  )}
                </div>
                {!readOnly && (
                  <div className="flex shrink-0 gap-1">
                    <button
                      type="button"
                      disabled={busy || keepRefused(s.globalEntry)}
                      onClick={() => onKeep(s.name)}
                      aria-label={`keep ${s.name}`}
                      className={BUTTON_PRIMARY_SM}
                    >
                      Keep
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => onDrop(s.name)}
                      aria-label={`drop ${s.name}`}
                      className={BUTTON_SECONDARY_SM}
                    >
                      Drop
                    </button>
                  </div>
                )}
              </div>
            ))}
          </div>
        </SettingsGroup>
      )}

      {form && (
        <McpServerForm
          initial={form.server}
          busy={busy}
          error={formError}
          onSubmit={onSave}
          onClose={() => setForm(null)}
        />
      )}

      {active && <ConflictModal conflict={active} busy={busy} onResolve={onResolve} onClose={() => setActive(null)} />}
    </div>
  );
}
