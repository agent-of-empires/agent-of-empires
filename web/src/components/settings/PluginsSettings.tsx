import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import { setPluginEnabled, startPluginUninstall, type PluginView } from "../../lib/api";
import {
  BACKDROP,
  BUTTON_DANGER,
  BUTTON_GHOST,
  BUTTON_INLINE,
  BUTTON_SECONDARY,
  CARD,
  DIALOG,
  ROWS,
} from "../../lib/surfaces";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { Notice, PanelMessage } from "../panelParts";
import { useConfirmKeys, useDialogFocus } from "../dialogHooks";
import { PluginDetailModal } from "./PluginDetailModal";
import { PluginInstallConsentModal } from "./PluginInstallConsentModal";
import { PluginJobProgressModal } from "./PluginJobProgressModal";
import { PluginMarketplace } from "./PluginMarketplace";
import { PluginPage } from "./PluginPage";
import { PluginRow, WEB_PLUGIN_ID } from "./PluginRow";
import { PluginUpdateConsentModal } from "./PluginUpdateConsentModal";
import { splitInstalled, updateFor } from "./installedPlugins";
import { usePluginMarketplace, usePluginUpdates, type PluginJobRef, type PluginList } from "./pluginFlows";
import { agoLabel } from "../../lib/suggestionTime";

type DetailTarget = Pick<Parameters<typeof PluginDetailModal>[0], "source" | "title" | "fallback" | "installCommand">;

interface Props {
  list: PluginList;
  readOnly?: boolean;
  initialMarketplaceFilter?: "suggestions";
  /** The plugin whose page is open, in place of the list. */
  pluginId: string | null;
  onOpenPlugin: (plugin: PluginView) => void;
  /** Leaves a plugin's page for the list. */
  onClosePlugin: () => void;
  /** A plugin was turned on or off, updated, installed or removed, which changes the settings there are. */
  onPluginsChanged?: () => void;
  /** The open plugin's settings rows; null when it has none to show. Unset, its page leaves the section out. */
  renderSettings?: (pluginId: string) => ReactNode;
}

/** Plugin management: the installed list, a page per plugin, and the marketplace. Mutations need an elevated
 *  session; the fetch interceptor handles `403 elevation_required`. */
export function PluginsSettings({
  list,
  readOnly = false,
  initialMarketplaceFilter,
  pluginId,
  onOpenPlugin,
  onClosePlugin,
  onPluginsChanged,
  renderSettings,
}: Props) {
  const { data, setData, error, setError, reload } = list;
  const [busy, setBusy] = useState(false);
  const [tab, setTab] = useState<"installed" | "marketplace">(
    initialMarketplaceFilter && !readOnly ? "marketplace" : "installed",
  );
  const [detail, setDetail] = useState<DetailTarget | null>(null);
  const [confirmUninstall, setConfirmUninstall] = useState<PluginView | null>(null);
  const marketplaceTabRef = useRef<HTMLButtonElement>(null);
  // The link goes away with the empty list, so focus moves to the tab it opened.
  const openMarketplace = () => {
    setTab("marketplace");
    marketplaceTabRef.current?.focus();
  };
  const uninstallDialogRef = useRef<HTMLDivElement | null>(null);
  const [uninstallOpener, setUninstallOpener] = useState<HTMLElement | null>(null);
  const askUninstall = (plugin: PluginView, opener: HTMLElement | null) => {
    setUninstallOpener(opener);
    setConfirmUninstall(plugin);
  };
  const cancelUninstall = () => {
    setConfirmUninstall(null);
    uninstallOpener?.focus();
  };
  const [confirmWebOff, setConfirmWebOff] = useState<PluginView | null>(null);
  const [job, setJob] = useState<PluginJobRef | null>(null);
  const updates = usePluginUpdates(setError, setJob);
  const market = usePluginMarketplace(setJob, initialMarketplaceFilter === "suggestions");
  const { discover } = market;

  useEffect(() => {
    if (!initialMarketplaceFilter || readOnly) return;
    const timer = setTimeout(() => {
      void discover();
    }, 0);
    return () => clearTimeout(timer);
    // Once on mount; the cleared timer makes a StrictMode remount fire it once.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // The page on screen, for work that outlives it.
  const shownPluginRef = useRef<string | null>(null);
  useEffect(() => {
    shownPluginRef.current = pluginId;
    return () => {
      shownPluginRef.current = null;
    };
  }, [pluginId]);

  useEffect(() => {
    if (!confirmUninstall) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const dialog = e
        .composedPath()
        .find((node) => node instanceof HTMLElement && node.getAttribute("aria-modal") === "true");
      if (dialog && dialog !== uninstallDialogRef.current) return;
      setConfirmUninstall(null);
      uninstallOpener?.focus();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [confirmUninstall, uninstallOpener]);

  const onToggle = async (plugin: PluginView, enabled: boolean) => {
    setBusy(true);
    setError(null);
    try {
      const result = await setPluginEnabled(plugin.id, enabled);
      if (result.kind === "ok") {
        setData(result.data);
        onPluginsChanged?.();
      } else {
        setError(result.message);
      }
    } finally {
      setBusy(false);
    }
  };

  const onConfirmUninstall = async () => {
    if (!confirmUninstall) return;
    const plugin = confirmUninstall;
    setConfirmUninstall(null);
    const res = await startPluginUninstall(plugin.id);
    if (res.kind === "ok") setJob({ id: res.jobId, title: `Uninstalling ${plugin.name}` });
    else setError(res.message);
  };

  if (!data && !error) {
    return <PanelMessage className="px-1">Loading plugins…</PanelMessage>;
  }

  const requestToggle = (plugin: PluginView, enabled: boolean) =>
    plugin.id === WEB_PLUGIN_ID && !enabled ? setConfirmWebOff(plugin) : void onToggle(plugin, enabled);

  const review = updates.review;
  const installed = splitInstalled(data?.plugins ?? [], updates.updates);
  const rows = (plugins: PluginView[]) => (
    <div className={`${CARD} !px-0 ${ROWS}`}>
      {plugins.map((plugin) => (
        <PluginRow
          key={plugin.id}
          plugin={plugin}
          update={updateFor(plugin, updates.updates[plugin.id])}
          readOnly={readOnly}
          toggleBusy={busy}
          updating={updates.updatingId === plugin.id}
          onOpen={() => onOpenPlugin(plugin)}
          onToggle={(enabled) => requestToggle(plugin, enabled)}
          onUpdate={() => void updates.preview(plugin)}
          onUninstall={(opener) => askUninstall(plugin, opener)}
        />
      ))}
    </div>
  );
  const opened = pluginId === null ? undefined : data?.plugins.find((p) => p.id === pluginId);
  return (
    <div className="space-y-4">
      {error && (pluginId !== null || tab === "installed") && (
        <PanelMessage tone="error" className="px-1">
          {error}
        </PanelMessage>
      )}
      {!data && (pluginId !== null || tab === "installed") && (
        <button type="button" className={BUTTON_GHOST} onClick={() => void reload()}>
          Retry
        </button>
      )}

      {opened && (
        <PluginPage
          key={opened.id}
          plugin={opened}
          update={updateFor(opened, updates.updates[opened.id])}
          readOnly={readOnly}
          toggleBusy={busy}
          updating={updates.updatingId === opened.id}
          checking={updates.checking}
          settings={renderSettings?.(opened.id)}
          onToggle={(enabled) => requestToggle(opened, enabled)}
          onCheckUpdate={() => void updates.check(data?.plugins ?? [])}
          onUpdate={() => void updates.preview(opened)}
          onUninstall={() => askUninstall(opened, document.activeElement as HTMLElement | null)}
          onOpenDetail={() =>
            setDetail({
              source: opened.source ?? "",
              title: opened.name,
              fallback: {
                version: opened.version,
                description: opened.description,
                capabilities: opened.capabilities,
                ui_contributions: opened.ui_contributions,
                icon: opened.icon,
                icon_asset_url: opened.icon_asset_url,
              },
            })
          }
        />
      )}
      {pluginId !== null && data && !opened && (
        <div className="space-y-3" data-testid="plugin-missing">
          <PanelMessage className="px-1">
            <code>{pluginId}</code> isn&apos;t installed.
          </PanelMessage>
          <button type="button" className={BUTTON_SECONDARY} onClick={onClosePlugin}>
            All plugins
          </button>
        </div>
      )}

      {/* Read-only (CityHall) hides the marketplace and every lifecycle control. */}
      {pluginId === null && !readOnly && (
        <div className="flex flex-wrap items-end gap-x-4 border-b border-surface-700/50 px-1">
          <div role="tablist" className="flex gap-4">
            {(["installed", "marketplace"] as const).map((t) => (
              <button
                key={t}
                ref={t === "marketplace" ? marketplaceTabRef : undefined}
                type="button"
                role="tab"
                aria-selected={tab === t}
                onClick={() => setTab(t)}
                data-testid={`plugins-tab-${t}`}
                className={`-mb-px min-h-9 max-md:min-h-11 cursor-pointer border-b-2 md:text-body max-md:text-[15px] capitalize transition-colors ${
                  tab === t
                    ? "border-brand-500 font-medium text-text-primary"
                    : "border-transparent text-text-dim hover:text-text-secondary"
                }`}
              >
                {t}
                {t === "installed" && data && (
                  <span className="ml-1.5 font-mono text-meta text-text-dim">{data.plugins.length}</span>
                )}
              </button>
            ))}
          </div>
          {tab === "installed" && (
            <span className="ml-auto flex items-center gap-2 pb-2 text-meta text-text-dim">
              {!updates.checking && updates.checkedAt !== null && <span>Checked {agoLabel(updates.checkedAt)}</span>}
              <button
                type="button"
                className={BUTTON_INLINE}
                disabled={updates.checking || !data}
                onClick={() => void updates.check(data?.plugins ?? [])}
                data-testid="plugins-check-updates"
              >
                {updates.checking ? "Checking…" : "Check for updates"}
              </button>
            </span>
          )}
        </div>
      )}

      {pluginId === null && tab === "marketplace" && (
        <PluginMarketplace
          market={market}
          installedSources={new Set(data?.plugins.map((p) => p.source))}
          onOpenDetail={setDetail}
        />
      )}

      {pluginId === null && tab === "installed" && (
        <div className="space-y-3">
          {data && data.load_errors.length > 0 && (
            <Notice tone="warning" title="Plugin load problems">
              {data.load_errors.map((e) => (
                <p key={e}>{e}</p>
              ))}
            </Notice>
          )}

          {data && (
            <>
              <InstalledSection
                title="Yours"
                aside={
                  installed.updateCount > 0 &&
                  `${installed.updateCount} ${installed.updateCount === 1 ? "update" : "updates"} available`
                }
                testId="plugins-yours"
              >
                {installed.yours.length === 0 ? (
                  <PanelMessage className="px-1" testId="plugins-empty">
                    No plugins of your own yet.{" "}
                    {!readOnly && (
                      <button type="button" className={BUTTON_INLINE} onClick={openMarketplace}>
                        Browse the Marketplace
                      </button>
                    )}
                  </PanelMessage>
                ) : (
                  rows(installed.yours)
                )}
              </InstalledSection>
              {installed.builtIn.length > 0 && (
                <InstalledSection
                  title="Built in"
                  aside="Part of AoE. You can turn these off, not remove them."
                  testId="plugins-built-in"
                >
                  {rows(installed.builtIn)}
                </InstalledSection>
              )}
            </>
          )}
        </div>
      )}

      {detail && <PluginDetailModal key={detail.source} {...detail} onClose={() => setDetail(null)} />}

      {review && (
        <PluginUpdateConsentModal
          key={review.plugin.id}
          consent={review.consent}
          name={review.plugin.name}
          fromVersion={review.fromVersion}
          toVersion={review.toVersion}
          changelog={review.changelog}
          busy={updates.busy}
          error={updates.reviewError}
          onApprove={() => void updates.approve()}
          onDecline={review.consent ? () => void updates.decline() : undefined}
          onClose={updates.closeReview}
        />
      )}

      {market.consent && (
        <PluginInstallConsentModal
          key={market.consent.fingerprint}
          consent={market.consent}
          busy={market.installBusy}
          error={market.installError}
          onApprove={() => void market.approveInstall()}
          onClose={market.closeConsent}
        />
      )}

      {confirmWebOff && (
        <WebDashboardOffConfirm
          onCancel={() => setConfirmWebOff(null)}
          onConfirm={() => {
            setConfirmWebOff(null);
            void onToggle(confirmWebOff, false);
          }}
        />
      )}

      {confirmUninstall && (
        <div
          ref={uninstallDialogRef}
          className={`fixed inset-0 z-50 flex items-center justify-center ${BACKDROP} p-4`}
          role="dialog"
          aria-modal="true"
          aria-label={`Uninstall ${confirmUninstall.name}`}
          onClick={cancelUninstall}
          data-testid="plugin-uninstall-confirm"
        >
          <div className={`w-full max-w-sm ${DIALOG} p-5 text-sm`} onClick={(e) => e.stopPropagation()}>
            <h2 className="mb-2 text-[15px] font-semibold text-text-primary">Uninstall {confirmUninstall.name}?</h2>
            <p className="mb-4 text-[13px] md:text-body leading-normal text-text-secondary">
              This removes the plugin's files, config entry, and lockfile entry from the host. You can reinstall it
              later from the marketplace.
            </p>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                className={BUTTON_GHOST}
                onClick={cancelUninstall}
                // Opened from a row's ⋯, whose item is gone; Cancel is the safe place to land.
                autoFocus
                data-testid="plugin-uninstall-cancel"
              >
                Cancel
              </button>
              <button
                type="button"
                className={BUTTON_DANGER}
                onClick={() => void onConfirmUninstall()}
                data-testid="plugin-uninstall-confirm-button"
              >
                Uninstall
              </button>
            </div>
          </div>
        </div>
      )}

      {job && (
        <PluginJobProgressModal
          jobId={job.id}
          title={job.title}
          onClose={() => {
            setJob(null);
            onPluginsChanged?.();
            void reload().then((next) => {
              // An uninstalled plugin's page has nothing left to show.
              const gone = opened && next && !next.plugins.some((p) => p.id === opened.id);
              if (gone && shownPluginRef.current === opened.id) onClosePlugin();
            });
          }}
        />
      )}
    </div>
  );
}

/** Disabling the Web dashboard plugin turns off the page the user is on once the Daemon restarts. */
function WebDashboardOffConfirm({ onConfirm, onCancel }: { onConfirm: () => void; onCancel: () => void }) {
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  // A ref, not state, so an Enter+click double fire is blocked before a re-render.
  const firedRef = useRef(false);
  const confirm = useCallback(() => {
    if (firedRef.current) return;
    firedRef.current = true;
    onConfirm();
  }, [onConfirm]);
  useDialogFocus(confirmButtonRef);
  useConfirmKeys(onCancel, confirm);

  return (
    <Dialog
      id="web-dashboard-off-dialog"
      title="Turn off the Web dashboard?"
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton onClick={onCancel} />
          <ConfirmButton
            buttonRef={confirmButtonRef}
            onClick={confirm}
            testId="web-dashboard-off-confirm"
            tone="danger"
          >
            Turn off
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        It keeps running until the Daemon restarts, then <code>aoe serve</code> won&apos;t start until you turn it back
        on.
      </p>
    </Dialog>
  );
}

function InstalledSection({
  title,
  aside,
  testId,
  children,
}: {
  title: string;
  aside: ReactNode;
  testId: string;
  children: ReactNode;
}) {
  return (
    <section className="space-y-2" aria-label={title} data-testid={testId}>
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 px-1">
        <h3 className="text-sm font-semibold text-text-primary">{title}</h3>
        {aside && <p className="text-meta text-text-dim">{aside}</p>}
      </div>
      {children}
    </section>
  );
}
