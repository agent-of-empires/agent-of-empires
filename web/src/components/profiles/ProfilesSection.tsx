import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate, useNavigationType } from "react-router-dom";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";
import { SETTINGS_TITLE_ID, settingsSubPageOf } from "../settings/settingsSubPage";
import {
  createProfile,
  deleteProfile,
  fetchProfiles,
  fetchMachineSettings,
  getProfileSettings,
  renameProfile,
  setDefaultProfile,
  type SaveOutcome,
} from "../../lib/api";
import type { HooksOverride, ProfileInfo, ProfileSettingsResponse } from "../../lib/types";
import { buildEffectiveHooks } from "../../lib/profileHooks";
import {
  BUTTON_DANGER,
  BUTTON_DANGER_GHOST_SM,
  BUTTON_GHOST,
  BUTTON_GHOST_SM,
  BUTTON_PRIMARY,
  BUTTON_SECONDARY,
  BUTTON_SECONDARY_SM,
  INPUT,
} from "../../lib/surfaces";
import { HooksReadOnlyPanel } from "./HooksReadOnlyPanel";
import { lateFailure } from "./lateFailure";
import { ProfileDescriptionField, type DraftState } from "./ProfileDescriptionField";
import { forgetDeletedProfile, profileNamed, useRefusedDrafts } from "./refusedDrafts";
import { McpToggles } from "../McpToggles";
import { validateProfileName } from "./profileName";
import { isImeComposing } from "../../lib/ime";
import { settingsPage, type TabId } from "../settings/settingsRoutes";

interface Props {
  readOnly?: boolean;
  onRenamed: () => Promise<void> | void;
  /** The Settings pages a Profile can override fields on; each gets a button that opens it scoped to the Profile. */
  editTabs: readonly TabId[];
  /** Set when the pages a Profile can change failed to load: shown with Retry in place of Edit configuration. */
  editTabsError?: { message: string; retry: () => void } | null;
}

const EXPLAINER =
  "A Profile is a separate set of Sessions, Projects and settings, like one for work and one for personal projects. Most people only need one.";

const DEFAULT_TAG =
  "shrink-0 rounded border border-dashed border-surface-600 px-1 font-mono text-[11px] md:text-meta text-text-secondary";

const PLUS_ICON = (
  <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" aria-hidden="true">
    <path d="M8 3v10M3 8h10" stroke="currentColor" strokeWidth="1.5" />
  </svg>
);

/** A rename names the Profile it was opened on. */
type NameInput = { mode: "create"; value: string } | { mode: "rename"; value: string; profile: string };

export function ProfilesSection({ readOnly, onRenamed, editTabs, editTabsError = null }: Props) {
  const navigate = useNavigate();
  const location = useLocation();
  const wide = useIsWideViewport();
  const [profiles, setProfiles] = useState<ProfileInfo[] | null>(null);
  const [picked, setPicked] = useState("");
  // A phone shows the list, then the picked Profile in its place, as its own history entry so Back returns to the list.
  const entryName = settingsSubPageOf(location.state)?.profile ?? null;
  const named = entryName !== null && !!profiles?.some((p) => p.name === entryName);
  const phoneDetail = named && !wide;
  // The Profile every control edits: the one this history entry names, at any width, so a resize never switches it.
  const selected = (named && entryName) || picked;
  // The detail a phone showed last, so leaving it returns focus to that row.
  const shownDetail = useRef<string | null>(null);
  const sectionRef = useRef<HTMLDivElement>(null);
  const wasDetail = useRef(false);
  // The Profile a reload or Forward reopens on, read once by the first load.
  const reopenDetail = useRef(entryName);
  // Settings load per selection; a result counts only for the selection that asked for it.
  const selection = useMemo(() => ({ name: selected }), [selected]);
  const [loaded, setLoaded] = useState<{
    selection: { name: string };
    profile: ProfileSettingsResponse | null;
    hooks: HooksOverride | undefined;
  } | null>(null);
  const current = loaded?.selection === selection ? loaded : null;
  const profileSettings = current?.profile ?? null;
  const globalHooks = current?.hooks;
  const [error, setError] = useState<string | null>(null);
  const [nameInput, setNameInput] = useState<NameInput | null>(null);
  // A rename form closes once another Profile is shown, by a click, Back, Forward or a resize.
  if (nameInput?.mode === "rename" && nameInput.profile !== selected) setNameInput(null);
  // Profiles whose description holds text not yet saved. Their fields stay mounted, hidden, while another Profile is
  // shown, so the text and its save outlive a Back, Forward or resize that no gate can hold.
  const [drafts, setDrafts] = useState<ReadonlySet<string>>(new Set());
  // Refused descriptions outlive the page, so one refused on the way out of Settings is reported when it comes back.
  const refused = useRefusedDrafts();
  const noteDraft = (name: string, state: DraftState) =>
    setDrafts((all) => {
      if ((state === "typed") === all.has(name)) return all;
      const next = new Set(all);
      if (state === "typed") next.add(name);
      else next.delete(name);
      return next;
    });
  // The Profile a delete confirmation is open for; it closes once another is shown, as the rename form does.
  const [confirmingDelete, setConfirmingDelete] = useState<string | null>(null);
  if (confirmingDelete !== null && confirmingDelete !== selected) setConfirmingDelete(null);
  // How many ways off the Profile shown are waiting; edits stay locked until all have finished, so none escapes a check.
  const [leaving, setLeaving] = useState(0);
  // Each mounted description field's flush, by Profile: the shown one and any kept hidden.
  const flushers = useRef(new Map<string, () => Promise<SaveOutcome>>());
  // Back and Forward moves seen, and whether the section is still mounted, for actions that finish later. The page's
  // own navigations don't count: React Router commits them in a transition after the state they go with, so a click
  // in between would read them as leaving. Counted during the commit, so no click lands before the count.
  const navigationType = useNavigationType();
  const history = useRef({ key: location.key, moves: 0, mounted: true });
  useLayoutEffect(() => {
    const seen = history.current;
    if (location.key !== seen.key && navigationType === "POP") seen.moves += 1;
    seen.key = location.key;
  });
  useLayoutEffect(() => {
    const seen = history.current;
    seen.mounted = true;
    return () => {
      seen.mounted = false;
    };
  }, []);
  // Set when the delete confirm closes without deleting, so focus returns to Delete rather than the page.
  const [refocusDelete, setRefocusDelete] = useState(false);
  useEffect(() => {
    if (!selection.name) return;
    let stale = false;
    Promise.all([getProfileSettings(selection.name), fetchMachineSettings()])
      .then(([profile, global]) => {
        if (!stale) setLoaded({ selection, profile, hooks: global?.hooks });
      })
      .catch(() => {
        if (!stale) setError("Couldn't load this Profile's settings.");
      });
    return () => {
      stale = true;
    };
  }, [selection]);

  const selectProfile = (name: string) => {
    setPicked(name);
    setConfirmingDelete(null);
    setRefocusDelete(false);
  };

  // Where an action that finished later leaves the selection: on `to` while it is still the newest action, else only
  // when the selection is still `from`, the Profile it renamed or deleted. A Profile picked meanwhile stays.
  const selectAfter = (here: () => boolean, from: string | null, to: string) => {
    if (here()) return selectProfile(to);
    setPicked((now) => (from !== null && now === from ? to : now));
  };

  // A repeat of an action on the same Profile while it is out is ignored: it would cancel the first one's navigation and
  // then fail against what the first one changed. Other actions and Profiles still go.
  const submitting = useRef(new Set<string>());
  const once = async (key: string, run: () => Promise<unknown>) => {
    if (submitting.current.has(key)) return;
    submitting.current.add(key);
    try {
      await run();
    } finally {
      submitting.current.delete(key);
    }
  };

  // Every way off the Profile shown waits for its description to save, and runs `go` only if it committed; otherwise
  // it shows `refusal` and the Profile stays open with its text and Try again. A null `refusal` goes on regardless.
  // Leaving the section (`everyKept`) also waits on the fields kept for other Profiles, and stays while any of those
  // didn't save; the banner names each. `go` navigates only while `here()`: a Back or Forward, or a newer action on
  // this page, meanwhile wins.
  const leave = async (refusal: string | null, go: (here: () => boolean) => unknown, everyKept = false) => {
    const startedOn = ++history.current.moves;
    const here = () => history.current.mounted && history.current.moves === startedOn;
    setLeaving((n) => n + 1);
    try {
      const kept = [...flushers.current].filter(([name]) => everyKept && name !== selected);
      const [shown, ...others] = await Promise.all([
        flushers.current.get(selected)?.() ?? "committed",
        ...kept.map(([, flush]) => flush()),
      ]);
      if (shown !== "committed" && refusal !== null) return setError(refusal);
      if (others.some((outcome) => outcome !== "committed")) return;
      await go(here);
    } finally {
      setLeaving((n) => n - 1);
    }
  };

  // What a refused description says when it stops an action; its Profile's next commit clears it.
  const refusedSave = (name: string) => `The description didn't save, so ${name} `;
  const stillOpen = () => `${refusedSave(selected)}is still open.`;

  const pickProfile = (name: string) => {
    if (name === selected) {
      // Still a newer action than any out, so one finishing later doesn't open another Profile over this one.
      history.current.moves += 1;
      return openDetail(name);
    }
    void leave(stillOpen(), (here) => {
      if (!here()) return;
      setError(null);
      selectProfile(name);
      openDetail(name);
    });
  };

  // An action's list read answered after a newer read was asked for is dropped: it would bring back what the newer
  // action removed. Its caller gets the list that applies instead, so a selection made from it names a Profile shown.
  // The first load and its Try again come before any action, so they aren't counted.
  const newestRead = useRef<Promise<ProfileInfo[]> | null>(null);
  const readProfiles = async () => {
    const read: Promise<ProfileInfo[]> = fetchProfiles().then((list) => {
      if (newestRead.current === read) setProfiles(list);
      return list;
    });
    newestRead.current = read;
    let applied = read;
    let list = await applied;
    while (newestRead.current !== null && newestRead.current !== applied) {
      applied = newestRead.current;
      list = await applied;
    }
    return list;
  };
  const reload = async () => void (await readProfiles());

  // Try again after a failed first load selects as the first load does: the Profile a reload reopens, else the default.
  const showLoaded = (list: ProfileInfo[]) => {
    setProfiles(list);
    const want = reopenDetail.current;
    const reopened = want !== null && list.some((p) => p.name === want) ? want : null;
    selectProfile(reopened ?? list.find((p) => p.is_default)?.name ?? list[0]?.name ?? "");
  };

  const openDetail = (name: string, replace = false) => {
    if (wide) {
      // A Profile page opened on a phone keeps naming the selection, so narrowing again shows the Profile its controls edit.
      const opened = settingsSubPageOf(location.state)?.profile;
      if (opened !== undefined && opened !== name) openDetailEntry(name, true);
      return;
    }
    openDetailEntry(name, replace);
  };

  const openDetailEntry = (name: string, replace: boolean) =>
    navigate(
      { pathname: location.pathname, search: location.search },
      { replace, state: { settingsSubPage: { label: name, back: "Profiles", profile: name } } },
    );

  // Entering the detail focuses the header's title (the Profile's name); going back to the list returns focus to the
  // row it was opened from. Widening keeps the detail on screen, so focus stays where it is.
  useEffect(() => {
    if (phoneDetail) {
      shownDetail.current = selected;
      document.getElementById(SETTINGS_TITLE_ID)?.focus();
    } else if (wasDetail.current && !wide) {
      const rows = sectionRef.current?.querySelectorAll<HTMLElement>("[data-profile]") ?? [];
      Array.from(rows)
        .find((row) => row.dataset.profile === shownDetail.current)
        ?.focus();
    }
    wasDetail.current = phoneDetail;
  }, [phoneDetail, selected, wide]);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      const list = await fetchProfiles();
      if (cancelled) return;
      setProfiles(list);
      const want = reopenDetail.current;
      const reopened = want !== null && list.some((p) => p.name === want) ? want : null;
      selectProfile(reopened ?? list.find((p) => p.is_default)?.name ?? list[0]?.name ?? "");
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const openInput = (input: NameInput) => {
    parkedFailure.current = null;
    setNameInput(input);
    setConfirmingDelete(null);
    setError(null);
  };

  const submission = useRef(0);
  const newestFailed = useRef(false);
  // An older submission's failure waits while the newer one's form is up, and shows once that form closes without an
  // error of its own; a newer failure replaces it.
  const parkedFailure = useRef<string | null>(null);
  const formOpen = useRef(false);
  useLayoutEffect(() => {
    formOpen.current = nameInput !== null;
    if (nameInput === null && parkedFailure.current !== null) {
      setError(parkedFailure.current);
      parkedFailure.current = null;
    }
  }, [nameInput]);
  const closeInput = () => {
    setNameInput(null);
    setError(null);
  };

  const submitName = async () => {
    if (!nameInput) return;
    const from = nameInput.mode === "rename" ? nameInput.profile : null;
    const trimmed = nameInput.value.trim();
    if (trimmed === from) return closeInput();
    const invalid = validateProfileName(trimmed);
    if (invalid) return setError(invalid);
    await once(from !== null ? `rename:${from}` : `create:${trimmed}`, () => {
      // A submission that finishes after a newer one leaves the form to that one. Only an accepted submission counts,
      // so an ignored repeat doesn't take the form from the one still out.
      const mine = ++submission.current;
      newestFailed.current = false;
      return leave(from !== null ? `${refusedSave(from)}wasn't renamed.` : stillOpen(), async (here) => {
        if (!(await (from !== null ? renameProfile(from, trimmed) : createProfile(trimmed)))) {
          const failure = from !== null ? `Couldn't rename ${from}.` : `Couldn't create ${trimmed}.`;
          const outcome = lateFailure({
            newest: submission.current === mine,
            newestFailed: newestFailed.current,
            formOpen: formOpen.current,
          });
          if (submission.current === mine) {
            newestFailed.current = true;
            parkedFailure.current = null;
          }
          if (outcome === "show") setError(failure);
          else if (outcome === "park") parkedFailure.current = failure;
          return;
        }
        profileNamed(trimmed);
        if (from !== null) await onRenamed();
        if (submission.current === mine) closeInput();
        await reload();
        selectAfter(here, from, trimmed);
        if (!here()) return;
        if (from === null) openDetail(trimmed);
        else if (named) openDetail(trimmed, true);
      });
    });
  };

  // The description belongs to the Profile going away, so its outcome doesn't stop the delete.
  const handleDelete = (name: string) =>
    once(`delete:${name}`, () =>
      leave(null, async (here) => {
        if (!(await deleteProfile(name))) {
          setRefocusDelete(true);
          setConfirmingDelete(null);
          return setError(`Couldn't delete ${name}.`);
        }
        setError(null);
        forgetDeletedProfile(name);
        const list = await readProfiles();
        selectAfter(here, name, list.find((p) => p.is_default)?.name ?? list[0]?.name ?? "");
        // The history entry names the deleted Profile at any width, so step back to the list as a phone's Back would.
        if (named && here()) navigate(-1);
      }),
    );

  const handleSetDefault = async (name: string) => {
    setError(null);
    if (await setDefaultProfile(name)) await reload();
    else setError(`Couldn't make ${name} the default.`);
  };

  const refusedElsewhere = (profiles ?? []).filter((p) => p.name !== selected && refused.has(p.name));
  const errorBanner = (error || refusedElsewhere.length > 0) && (
    <div role="alert" className="px-3 py-2 bg-status-error/10 border border-status-error/30 rounded-lg">
      {error && <p className="text-[15px] md:text-body text-status-error">{error}</p>}
      {refusedElsewhere.map((p) => (
        <p key={p.name} className="text-[15px] md:text-body text-status-error">
          The description for {p.name} didn't save. Open {p.name} to try again.
        </p>
      ))}
    </div>
  );

  const nameField = (label: string, submitLabel: string) =>
    nameInput && (
      <div className="flex flex-wrap gap-2">
        <input
          type="text"
          aria-label={label}
          value={nameInput.value}
          autoFocus
          onChange={(e) => {
            setNameInput({ ...nameInput, value: e.target.value });
            setError(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) void submitName();
            if (e.key === "Escape") closeInput();
          }}
          className={`${INPUT} flex-1 min-w-40 !w-auto`}
        />
        <button type="button" onClick={() => void submitName()} className={BUTTON_PRIMARY}>
          {submitLabel}
        </button>
        <button type="button" onClick={closeInput} className={BUTTON_GHOST}>
          Cancel
        </button>
      </div>
    );

  const newProfile =
    !readOnly &&
    (nameInput?.mode === "create" ? (
      nameField("New Profile name", "Create")
    ) : (
      <button
        type="button"
        onClick={() => openInput({ mode: "create", value: "" })}
        className={`${BUTTON_SECONDARY} self-start`}
      >
        {PLUS_ICON}
        New Profile
      </button>
    ));

  const explainer = <p className="text-[15px] md:text-body leading-normal text-text-secondary">{EXPLAINER}</p>;

  if (profiles === null) {
    return (
      <div className="space-y-4" data-testid="profiles-section">
        {explainer}
      </div>
    );
  }

  if (profiles.length === 0) {
    return (
      <div className="space-y-4" data-testid="profiles-section">
        {explainer}
        <p className="text-[15px] md:text-body text-status-error">Couldn't load your Profiles.</p>
        <button type="button" onClick={() => void fetchProfiles().then(showLoaded)} className={BUTTON_SECONDARY_SM}>
          Try again
        </button>
      </div>
    );
  }

  const single = profiles.length === 1;
  const [only] = profiles;
  const selectedInfo = single ? undefined : profiles.find((p) => p.name === selected);
  const isDefault = selectedInfo?.is_default ?? false;
  // The Profile on screen, a lone one included; its configuration shows either way.
  const shown = single ? only : selectedInfo;
  // Description fields sit at one place in the tree in every layout, so no layout change remounts one holding text
  // not yet saved. With one Profile, only a field holding such text shows, for its Try again.
  const fields = profiles.filter((p) => drafts.has(p.name) || refused.has(p.name) || (!single && p.name === selected));

  const renameButton = selectedInfo && !readOnly && (
    <button
      type="button"
      aria-label={`Rename ${selectedInfo.name}`}
      onClick={() => openInput({ mode: "rename", value: selectedInfo.name, profile: selectedInfo.name })}
      className={BUTTON_GHOST_SM}
    >
      <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" aria-hidden="true">
        <path
          d="M3 13l.6-2.6L10.8 3.2a1.2 1.2 0 0 1 1.7 0l.3.3a1.2 1.2 0 0 1 0 1.7L5.6 12.4 3 13z"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.3"
        />
      </svg>
    </button>
  );

  return (
    <div ref={sectionRef} className="space-y-4" data-testid="profiles-section">
      {/* A phone's Profile page is titled by the header and keeps the explainer to the list. */}
      {(single || !phoneDetail) && explainer}
      {errorBanner}
      {single && only && (
        <div className="flex flex-col gap-3 rounded-xl max-md:rounded-2xl border border-dashed border-surface-600 p-4">
          <h3 className="text-[16px] md:text-body font-medium text-text-primary">{only.name}</h3>
          <p className="text-[15px] md:text-body leading-normal text-text-secondary">
            You have one Profile. Add another to keep a client or side project's Sessions and settings separate.
          </p>
          {newProfile}
        </div>
      )}
      <div
        className={
          single ? undefined : "md:grid md:grid-cols-[13rem_minmax(0,1fr)] md:border-t md:border-surface-700/40"
        }
      >
        {!single && (
          <div
            className={`flex flex-col gap-3 md:pt-4 md:pr-4 md:border-r md:border-surface-700/40 ${phoneDetail ? "max-md:hidden" : ""}`}
          >
            <div
              role="group"
              aria-label="Profiles"
              className="flex flex-col md:gap-0.5 max-md:bg-surface-800 max-md:border max-md:border-surface-700/50 max-md:rounded-2xl max-md:shadow-md max-md:overflow-hidden"
            >
              {profiles.map((p) => (
                <button
                  key={p.name}
                  data-profile={p.name}
                  type="button"
                  aria-current={p.name === selected ? "true" : undefined}
                  onClick={() => pickProfile(p.name)}
                  className={`flex items-center gap-2 text-left cursor-pointer md:min-h-8 md:px-3 md:rounded-md md:text-body max-md:min-h-12 max-md:px-4 max-md:text-[16px] max-md:[&:not(:last-child)]:shadow-[inset_0_-1px_0_color-mix(in_srgb,var(--color-surface-600)_45%,transparent)] max-md:active:bg-surface-700/60 ${
                    p.name === selected
                      ? "md:bg-surface-700/70 text-text-primary"
                      : "text-text-secondary max-md:text-text-primary md:hover:bg-surface-800/60"
                  }`}
                >
                  <span className="flex-1 min-w-0 flex flex-wrap items-center gap-x-2 gap-y-0.5 md:py-1">
                    <span className="min-w-0 max-w-full truncate">{p.name}</span>
                    {p.is_default && <span className={DEFAULT_TAG}>Opens by default</span>}
                  </span>
                  <svg className="md:hidden w-3.5 h-3.5 text-text-dim" viewBox="0 0 12 12" aria-hidden="true">
                    <path d="M4.5 2l4.5 4-4.5 4" stroke="currentColor" strokeWidth="1.5" fill="none" />
                  </svg>
                </button>
              ))}
            </div>
            {newProfile}
          </div>
        )}

        <div className={single ? "min-w-0" : `min-w-0 md:pt-4 md:pl-5 ${phoneDetail ? "" : "max-md:hidden"}`}>
          <div className="flex flex-col gap-5">
            {selectedInfo &&
              (nameInput?.mode === "rename" ? (
                nameField("Profile name", "Rename")
              ) : phoneDetail && readOnly && !isDefault ? null : (
                <div className="flex flex-wrap items-center gap-2 pb-3 border-b border-surface-700/40">
                  {!phoneDetail && (
                    <h3 className="text-[17px] md:text-base font-semibold text-text-primary truncate">
                      {selectedInfo.name}
                    </h3>
                  )}
                  {!phoneDetail && renameButton}
                  {isDefault && <span className={DEFAULT_TAG}>Opens by default</span>}
                  <span className="flex-1" />
                  {/* A phone keeps Rename with the Profile's other actions, since the header holds its name. */}
                  {!readOnly && (phoneDetail || (!isDefault && confirmingDelete === null)) && (
                    <div role="group" aria-label="Profile actions" className="flex items-center gap-2">
                      {phoneDetail && renameButton}
                      {!isDefault && confirmingDelete === null && (
                        <>
                          <button
                            type="button"
                            onClick={() => void handleSetDefault(selectedInfo.name)}
                            className={BUTTON_GHOST_SM}
                          >
                            Make default
                          </button>
                          <button
                            type="button"
                            autoFocus={refocusDelete}
                            onClick={() => {
                              setError(null);
                              setRefocusDelete(false);
                              setConfirmingDelete(selectedInfo.name);
                            }}
                            className={BUTTON_DANGER_GHOST_SM}
                          >
                            Delete
                          </button>
                        </>
                      )}
                    </div>
                  )}
                </div>
              ))}

            {selectedInfo && confirmingDelete !== null && !isDefault && (
              <div
                role="group"
                aria-label={`Delete ${selectedInfo.name}`}
                className="flex flex-col gap-3 rounded-lg border border-status-error/40 bg-status-error/10 p-3"
              >
                <p className="text-[15px] md:text-body text-text-primary">
                  Delete {selectedInfo.name}? Its Sessions list and settings are removed, and this can't be undone.
                </p>
                <div className="flex flex-wrap gap-2">
                  <button type="button" onClick={() => void handleDelete(selectedInfo.name)} className={BUTTON_DANGER}>
                    Delete {selectedInfo.name}
                  </button>
                  <button
                    type="button"
                    autoFocus
                    onClick={() => {
                      setRefocusDelete(true);
                      setConfirmingDelete(null);
                    }}
                    className={BUTTON_GHOST}
                  >
                    Cancel
                  </button>
                </div>
              </div>
            )}

            {fields.map((p) => (
              <div key={`description:${p.name}`} hidden={!single && p.name !== selected}>
                <ProfileDescriptionField
                  profile={p.name}
                  stored={p.name === selected && profileSettings ? (profileSettings.description ?? "") : null}
                  readOnly={readOnly || leaving > 0}
                  onDraft={(state) => {
                    noteDraft(p.name, state);
                    if (state === "committed") setError((e) => (e?.startsWith(refusedSave(p.name)) ? null : e));
                  }}
                  flushers={flushers}
                />
              </div>
            ))}

            {shown && editTabsError && (
              <div>
                <h4 className="text-[15px] md:text-sm font-semibold text-text-primary mb-2">Edit configuration</h4>
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-sm text-status-error-text">{editTabsError.message}</span>
                  <button type="button" onClick={editTabsError.retry} className={BUTTON_SECONDARY_SM}>
                    Retry
                  </button>
                </div>
              </div>
            )}

            {shown && !editTabsError && editTabs.length > 0 && (
              <div>
                <h4 className="text-[15px] md:text-sm font-semibold text-text-primary mb-2">Edit configuration</h4>
                <div className="flex flex-wrap gap-2">
                  {editTabs.map((tab) => (
                    <button
                      key={tab}
                      type="button"
                      onClick={() =>
                        void leave(
                          stillOpen(),
                          (here) => here() && navigate(`/settings/${tab}?profile=${encodeURIComponent(shown.name)}`),
                          true,
                        )
                      }
                      className={BUTTON_SECONDARY_SM}
                    >
                      {settingsPage(tab).label} &rarr;
                    </button>
                  ))}
                </div>
              </div>
            )}

            {shown && <HooksReadOnlyPanel groups={buildEffectiveHooks(profileSettings?.hooks, globalHooks)} />}

            {shown && (
              <McpToggles key={shown.name} scope={{ layer: "profile", profile: shown.name }} readOnly={readOnly} />
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
