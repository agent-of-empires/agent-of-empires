import { useState } from "react";
import { BUTTON_DANGER_GHOST_SM, BUTTON_GHOST_SM } from "../../../lib/surfaces";
import { CommentMarkdown } from "./CommentMarkdown";
import { CommentForm } from "./CommentForm";
import type { AnchoredComment } from "./types";

interface Props {
  anchored: AnchoredComment;
  onSave: (id: string, body: string) => void;
  onDelete: (id: string) => void;
}

/** A saved comment; stale ones stay editable and show a `[stale]` chip. */
export function CommentCard({ anchored, onSave, onDelete }: Props) {
  const [editing, setEditing] = useState(false);
  const { comment, status } = anchored;

  if (editing) {
    return (
      <CommentForm
        startLine={comment.startLine}
        endLine={comment.endLine}
        side={comment.side}
        initialBody={comment.body}
        onSave={(body) => {
          onSave(comment.id, body);
          setEditing(false);
        }}
        onCancel={() => setEditing(false)}
      />
    );
  }

  const range =
    comment.startLine === comment.endLine
      ? `line ${comment.startLine}`
      : `lines ${comment.startLine}-${comment.endLine}`;

  return (
    <div className="border-y border-surface-700/40 bg-surface-850 px-3 py-2">
      <div className="flex items-center gap-2 mb-1.5 text-[12px] md:text-meta font-mono">
        <span className="text-text-secondary">
          {range} ({comment.side})
        </span>
        {status === "stale" && (
          <span
            className="px-1 rounded bg-status-error/15 text-status-error"
            title="The line range no longer appears in the current diff. The comment will still be sent to the agent using the original snippet."
          >
            stale
          </span>
        )}
        <div className="ml-auto flex items-center gap-1">
          <button type="button" onClick={() => setEditing(true)} className={BUTTON_GHOST_SM}>
            Edit
          </button>
          <button type="button" onClick={() => onDelete(comment.id)} className={BUTTON_DANGER_GHOST_SM}>
            Delete
          </button>
        </div>
      </div>
      <div className="text-[13px] md:text-body text-text-primary">
        <CommentMarkdown text={comment.body} />
      </div>
    </div>
  );
}
