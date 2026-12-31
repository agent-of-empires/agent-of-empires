import { useState } from "react";

import { answerAccessRequest, type SessionMutation } from "../../lib/api";
import { MCP_ACCESS_SUMMARY } from "../../lib/mcpAccess";
import type { AccessRequest, McpAccessChoice } from "../../lib/types";
import { Shield } from "lucide-react";
import { useServerDown, OFFLINE_TITLE } from "../../lib/connectionState";
import { INPUT } from "../../lib/surfaces";
import {
  PROMPT_CARD,
  PROMPT_CARD_HEADER,
  PROMPT_ERROR,
  PROMPT_KIND,
  PROMPT_PRIMARY,
  PROMPT_REFUSE,
} from "./promptCard";
import { SessionLink } from "../SessionLink";

type Level = Exclude<McpAccessChoice, "inherit">;

const LEVELS: { value: Level; label: string }[] = [
  { value: "tree", label: "Own tree" },
  { value: "profile", label: "Whole profile" },
  { value: "full", label: "Everything" },
];
const RANK: Record<Level, number> = { tree: 0, profile: 1, full: 2 };

interface Props {
  sessionId: string;
  request: AccessRequest;
  /** Title of the session a link or adopt names; the id stands in when it is not listed. */
  peerTitle?: string;
  /** The aoe tools reach of that session, when it is listed. */
  peerLevel?: McpAccessChoice;
  /** Applies the session the Daemon returns once the answer is saved. */
  onSessionMutation?: (mutation: SessionMutation) => void;
}

function PeerLevel({ level }: { level?: McpAccessChoice }) {
  if (!level) return null;
  return (
    <span className="block font-normal text-text-secondary" data-testid="access-request-peer-level">
      Its aoe tools reach: {MCP_ACCESS_SUMMARY[level]}.
    </span>
  );
}

/** The ask a Session made through `request_access`, `request_link` or `request_adopt`, with the user's answer. */
export function AccessRequestCard({ sessionId, request, peerTitle, peerLevel, onSessionMutation }: Props) {
  const asked: Level = request.kind === "escalate" ? request.level : "tree";
  const [level, setLevel] = useState<Level>(asked);
  const offline = useServerDown();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [answeredId, setAnsweredId] = useState<number | null>(null);

  const answer = async (accept: boolean) => {
    setBusy(true);
    setError(null);
    const result = await answerAccessRequest(sessionId, {
      request_id: request.id,
      accept,
      ...(accept && request.kind === "escalate" && level !== asked ? { level } : {}),
    });
    setBusy(false);
    if (result.ok) {
      if (result.mutation) onSessionMutation?.(result.mutation);
      setAnsweredId(request.id);
    } else if (result.code && result.code !== "elevation_required" && result.message) {
      setError(result.message);
    } else {
      setError(
        accept
          ? "Could not apply the request. If a passphrase prompt appeared, enter it and allow again."
          : "Could not refuse the request.",
      );
    }
  };

  const kind = {
    escalate: "Reach request",
    adopt: "Adopt request",
    link: "Link request",
    find: "Search request",
  }[request.kind];
  const action = { escalate: "Grant", adopt: "Adopt", link: "Link", find: "Search" }[request.kind];
  if (answeredId === request.id) return null;
  const blocked = busy || offline;
  const dim = blocked ? "cursor-not-allowed opacity-50" : "";

  return (
    <div
      className={`${PROMPT_CARD} border-brand-700/40 bg-surface-850`}
      role="alertdialog"
      aria-label={`Approval needed: ${kind}`}
      data-testid="access-request-card"
    >
      <div className={PROMPT_CARD_HEADER}>
        <Shield className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        <span className={PROMPT_KIND}>Approval needed</span>
        <span className="shrink-0 font-mono text-meta text-text-secondary">{kind}</span>
      </div>
      <div className="min-w-0 break-words px-3 py-2 text-[13px] md:text-body leading-snug">
        {request.kind === "escalate" ? (
          <span className="font-medium">
            This session asks to widen its aoe tools reach to {MCP_ACCESS_SUMMARY[request.level]}.
          </span>
        ) : request.kind === "find" ? (
          <span className="font-medium">
            This session asks to search your sessions by title for{" "}
            <span className="font-mono" data-testid="access-request-keywords">
              {request.keywords.join(", ")}
            </span>
            . It learns the id and title of up to ten matching sessions in this profile.
          </span>
        ) : request.kind === "adopt" ? (
          <span className="font-medium">
            This session asks to adopt{" "}
            <SessionLink sessionId={request.child} testId="access-request-peer">
              {peerTitle ?? request.child.slice(0, 8)}
            </SessionLink>{" "}
            as its child. It then manages that session and the sessions it started: it can send them prompts, read their
            output and approve their tool calls, and it receives their reports.
            <PeerLevel level={peerLevel} />
          </span>
        ) : (
          <span className="font-medium">
            This session asks to be linked with{" "}
            <SessionLink sessionId={request.peer} testId="access-request-peer">
              {peerTitle ?? request.peer.slice(0, 8)}
            </SessionLink>
            . Each can then send the other prompts and read its output, so either can have the other act with its own
            reach.
            <PeerLevel level={peerLevel} />
          </span>
        )}
        <blockquote className="mt-1 whitespace-pre-wrap border-l-2 border-surface-600 pl-2 text-text-secondary">
          {request.reason}
        </blockquote>
      </div>
      {error && (
        <p data-testid="access-request-error" className={`${PROMPT_ERROR} pb-2`}>
          {error}
        </p>
      )}
      {offline && <p className={`${PROMPT_ERROR} pb-2`}>{OFFLINE_TITLE}</p>}
      <div className="flex flex-wrap items-stretch gap-1.5 p-2">
        {request.kind === "escalate" && (
          <select
            aria-label="Level to grant"
            data-testid="access-request-level"
            value={level}
            disabled={blocked}
            onChange={(e) => setLevel(e.target.value as Level)}
            className={`${INPUT} !w-auto`}
          >
            {LEVELS.filter((l) => RANK[l.value] <= RANK[asked]).map((l) => (
              <option key={l.value} value={l.value}>
                {l.label}
              </option>
            ))}
          </select>
        )}
        <button
          type="button"
          disabled={blocked}
          onClick={() => void answer(true)}
          data-testid="access-request-allow"
          className={`${PROMPT_PRIMARY} flex-1 ${dim}`}
        >
          {action}
        </button>
        <button
          type="button"
          disabled={blocked}
          onClick={() => void answer(false)}
          data-testid="access-request-deny"
          className={`${PROMPT_REFUSE} flex-1 ${dim}`}
        >
          Deny
        </button>
      </div>
    </div>
  );
}
