import { useState } from "react";
import { BUTTON_GHOST, BUTTON_INLINE, BUTTON_PRIMARY, INPUT } from "../../lib/surfaces";
import type { AttachProjectResult } from "../../lib/api";
import { ProjectSearchList } from "../session-wizard/steps/ProjectSearchList";
import { useProjectPicker } from "../session-wizard/steps/projectPicker";
import { SidebarModal } from "./SidebarModal";
import { isImeComposing } from "../../lib/ime";

function workerSummary(res: AttachProjectResult): string {
  switch (res.worker) {
    case "restarted":
      return "The agent is restarting with the attached repo.";
    case "restart_failed":
      return res.message
        ? `The repo is attached, but the session did not restart: ${res.message}`
        : "The repo is attached, but the session did not restart.";
    default:
      return "The repo is attached; nothing had to be restarted.";
  }
}

/** Attaches another repo to an existing session. Reports the worker outcome instead of
 *  closing on success, since a 200 can still mean the agent did not restart. */
export function AddProjectModal({
  title,
  profile,
  onCancel,
  onSubmit,
  onDone,
}: {
  title: string;
  profile: string | undefined;
  onCancel: () => void;
  onSubmit: (project: string, attachExistingBranch: boolean) => Promise<AttachProjectResult>;
  onDone: () => void;
}) {
  const [project, setProject] = useState("");
  const {
    loading,
    error: projectsError,
    retry,
    query,
    setQuery,
    filteredSaved,
    filteredRecent,
    hasPicks,
  } = useProjectPicker(profile);
  const [attachExistingBranch, setAttachExistingBranch] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<AttachProjectResult | null>(null);

  const submit = async () => {
    if (busy) return;
    const trimmed = project.trim();
    if (!trimmed) {
      setError("Pick a project or enter a repo path.");
      return;
    }
    setBusy(true);
    setError(null);
    const res = await onSubmit(trimmed, attachExistingBranch);
    setBusy(false);
    if (!res.ok) {
      setError(res.message ?? "Failed to attach the project.");
      return;
    }
    setResult(res);
  };

  // Dismissal is locked mid-request: the attach lands either way, and closing would hide its outcome.
  return (
    <SidebarModal
      testId="add-project-modal"
      label="Add project"
      heading="Add project"
      title={title}
      locked={busy}
      onCancel={onCancel}
    >
      {result ? (
        <AttachResult result={result} />
      ) : (
        <div className="px-4 py-3 flex flex-col gap-3">
          {projectsError && (
            <div role="alert" className="text-sm text-status-warning-text">
              Projects could not be loaded. You can still enter a path.
              <button type="button" onClick={retry} className={`${BUTTON_INLINE} ml-2`}>
                Retry
              </button>
            </div>
          )}
          {!loading && hasPicks && (
            <div className="max-h-72 overflow-y-auto">
              <ProjectSearchList
                query={query}
                onQueryChange={setQuery}
                filteredSaved={filteredSaved}
                filteredRecent={filteredRecent}
                isSelected={(path) => project === path}
                onSelect={(path) => {
                  setProject(path);
                  setError(null);
                }}
              />
            </div>
          )}
          <input
            type="text"
            autoFocus
            aria-label="Project to attach"
            disabled={busy}
            value={project}
            onChange={(e) => {
              setProject(e.target.value);
              setError(null);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !isImeComposing(e)) {
                e.preventDefault();
                void submit();
              }
            }}
            placeholder="or enter a project name or /path/to/repo"
            data-testid="add-project-modal-input"
            className={`${INPUT} font-mono`}
          />
          <label className="flex items-center gap-2 text-sm text-text-secondary cursor-pointer">
            <input
              type="checkbox"
              disabled={busy}
              checked={attachExistingBranch}
              onChange={(e) => setAttachExistingBranch(e.target.checked)}
              data-testid="add-project-modal-attach-existing-branch"
            />
            Reuse a branch that already exists there
          </label>
          <div
            data-testid="add-project-modal-restart-warning"
            className="text-[11px] md:text-meta text-status-warning-text"
          >
            Attaching turns this session into a multi-repo workspace. Unless it already is one, its working directory
            moves, so the session and its agent worker are stopped for the move and started again. A conversation bound
            to the old working directory blocks the move; an eligible session is not guaranteed to resume its
            conversation.
          </div>
          {error && (
            <div data-testid="add-project-modal-error" className="text-[11px] md:text-meta text-status-error">
              {error}
            </div>
          )}
        </div>
      )}

      <div className="px-4 py-3 border-t border-surface-700/40 flex justify-end gap-2">
        {result ? (
          <button onClick={onDone} data-testid="add-project-modal-done" className={BUTTON_PRIMARY}>
            Done
          </button>
        ) : (
          <>
            <button onClick={onCancel} className={BUTTON_GHOST}>
              Cancel
            </button>
            <button
              onClick={() => void submit()}
              disabled={busy}
              data-testid="add-project-modal-submit"
              className={BUTTON_PRIMARY}
            >
              {busy ? "Attaching…" : "Attach"}
            </button>
          </>
        )}
      </div>
    </SidebarModal>
  );
}

function AttachResult({ result }: { result: AttachProjectResult }) {
  return (
    <div className="px-4 py-3 flex flex-col gap-2">
      <div data-testid="add-project-modal-result" className="text-[13px] md:text-body text-text-primary">
        Attached <span className="font-mono">{result.name}</span>
        {result.branch && (
          <>
            {" on "}
            <span className="font-mono">{result.branch}</span>
            {result.branchCreated === false && (
              <span className="text-text-secondary"> (existing branch, left in place)</span>
            )}
          </>
        )}
      </div>
      {result.movedTo && (
        <div data-testid="add-project-modal-moved-to" className="text-meta text-text-secondary">
          This session is now a multi-repo workspace; its working directory moved to{" "}
          <span className="font-mono break-all">{result.movedTo}</span>
        </div>
      )}
      <div className="text-meta text-text-secondary">{workerSummary(result)}</div>
      {result.warnings?.map((w) => (
        <div key={w} className="text-[11px] md:text-meta text-status-warning-text">
          {w}
        </div>
      ))}
    </div>
  );
}
