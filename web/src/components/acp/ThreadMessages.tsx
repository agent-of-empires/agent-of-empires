import { createContext, Fragment, type ReactNode, useContext, useEffect, useId, useMemo, useState } from "react";

import { MessagePrimitive, useAui, useAuiState } from "@assistant-ui/react";
import { FileText } from "lucide-react";

import {
  isElicitationAnswersPayload,
  type AcpState,
  type ActivityRow,
  type ToolCall,
  type ToolOutputBlock,
} from "../../lib/acpTypes";
import { parseJsonObject } from "../../lib/acpArgs";
import { pickDiffs } from "../../lib/diffPreview";
import { pickMemoryRecall } from "../../lib/memoryRecall";
import { pickToolPresentation } from "../../lib/toolPresentation";
import { openInNewTab } from "../../lib/openInNewTab";
import { attachmentCaption } from "./attachmentCaption";
import { ArtifactImage } from "./artifactMedia";
import { DismissLabelledPromptContext, PutBackLabelledPromptContext } from "./dismissLabelledPrompt";
import { DiffCommentsUserCard } from "../diff/comments/DiffCommentsUserCard";
import {
  diffCommentsPromptText,
  isDiffCommentsCardPayload,
  parseDiffCommentsSentinel,
} from "../diff/comments/buildPrompt";
import {
  type GroupReasoning,
  OUTCOME_UNKNOWN,
  SUBAGENT_TASK_NAME,
  TODO_GROUP_NAME,
  TOOL_GROUP_NAME,
  UNCONFIRMED_SEND,
} from "./activityMessages";
import { ElicitationAnswerCard } from "./ElicitationAnswerCard";
import { SessionLink } from "../SessionLink";
import { CopyMarkdownButton } from "./CopyMarkdownButton";
import { Spinner } from "../SandboxImageBanner";
import { Markdown } from "./Markdown";
import { MessageCopyMenu } from "./MessageCopyMenu";
import { messageActionRows, PromptActionsContext, type MessageAction } from "./messageActions";
import { messageToMarkdown, type MessagePart } from "./messageMarkdown";
import { messageBodyText, selectMessageText, useMessageMenu, type MessagePress } from "./useMessageMenu";
import { useCopy } from "./useCopy";
import { MessageTime } from "./MessageTime";
import { AsyncSubagentCard, SubagentCard, ToolGroupCard } from "./GroupToolCards";
import { TodoGroupCard } from "./TodoCards";
import { ToolCard } from "./ToolCards";
import { WithheldReply } from "./ToolCardChrome";

// While a finger is down, so the browser's callout and selection don't open over the message menu.
const PRESSING = "data-pressing:select-none data-pressing:[-webkit-touch-callout:none]";

// True while the parts render inside one shared bubble, so text drops its own.
const SharedBubbleContext = createContext(false);

// Most resends go within a moment; a mark only for a wait long enough to notice.
const SENDING_AGAIN_AFTER_MS = 400;
// True while this message's resend has waited that long.
const SendingAgainContext = createContext(false);

/** A bubble's copy row, with the resend mark beside the copy button. The mark sits outside the reveal, so it shows
 *  while the button is hover-only. Screen readers get the message's status line instead. */
function CopyRow({ children }: { children?: ReactNode }) {
  const sendingAgain = useContext(SendingAgainContext);
  if (!sendingAgain && !children) return null;
  return (
    <div className="acp-copy-row flex items-center gap-1.5">
      {sendingAgain && (
        <span
          aria-hidden
          data-testid="user-message-sending-again-mark"
          className="flex items-center gap-1 text-meta italic text-text-secondary"
        >
          <Spinner size="h-3 w-3" />
          Sending again
        </span>
      )}
      {children && <div className="acp-copy-reveal">{children}</div>}
    </div>
  );
}

const NO_ROWS: readonly ActivityRow[] = [];

const LABEL_NEWS = {
  notSent: "Your message was not sent.",
  unconfirmed: "Your message may not have been sent.",
  outcomeUnknown: "The outcome of your message is unknown.",
};

/** Says politely when a message is marked; rows already marked when it mounts (after a reload) or when older history
 *  loads are not news. The transcript stays outside it. */
export function SendResultStatus({
  rows,
  serverRows = NO_ROWS,
  error = null,
}: {
  rows: readonly ActivityRow[];
  serverRows?: readonly ActivityRow[];
  /** The error strip, which says why a refused message went back to the composer. */
  error?: AcpState["interactionError"];
}) {
  const [seen, setSeen] = useState(() => {
    const labels = labelsOf(rows, serverRows);
    // What was said about each message sent here, label null for nothing yet. It outlives the row, whose server row may
    // come back late, after a refusal or a reconnect.
    const said = new Map(rows.map((r): [string, Said] => [r.id, labels.get(r.id) ?? { label: null }]));
    return { rows, serverRows, error, labels, said };
  });
  const [notice, setNotice] = useState({ text: "", count: 0 });
  // A refusal can change only the error, when the server row already took the place of this one.
  if (seen.rows !== rows || seen.serverRows !== serverRows || seen.error !== error) {
    const labels = labelsOf(rows, serverRows);
    const said = new Map(seen.said);
    let next: string | null = null;
    const refused = error?.promptId;
    if (refused && said.get(refused)?.label === null && !labels.get(refused)?.label) {
      said.set(refused, { label: "notSent", seq: labels.get(refused)?.seq ?? said.get(refused)?.seq });
      next = error.message;
    }
    for (const [id, { label, seq }] of labels) {
      const row = rows.find((r) => r.id === id);
      const known = said.get(id) ?? seen.labels.get(id);
      // A later attempt under the same id is another send, as is the message put in again here.
      const again = (known?.seq !== undefined && seq !== undefined && seq > known.seq) || (row && label === null);
      const before = again ? null : known?.label;
      const mine = row !== undefined || said.has(id);
      const news = label !== null && before !== label && (mine || before !== undefined);
      if (mine) {
        // A send here makes the message the newest one kept.
        if (row) said.delete(id);
        said.set(id, { label: news || again ? label : (before ?? null), seq: seq ?? known?.seq });
      }
      if (!news) continue;
      const reason = (row ?? serverRows.find((r) => r.id === id))?.sendFailure;
      next = LABEL_NEWS[label];
      if (reason) next = `${next} ${reason}`;
    }
    for (const id of said.keys()) {
      if (said.size <= SAID_KEPT) break;
      said.delete(id);
    }
    setSeen({ rows, serverRows, error, labels, said });
    if (next !== null) setNotice({ text: next, count: notice.count + 1 });
  }
  // A new node per notice, so a repeated one is announced again; the region itself stays mounted.
  return (
    <div role="status" aria-live="polite" className="sr-only" data-testid="send-result-status">
      {notice.count > 0 && <span key={notice.count}>{notice.text}</span>}
    </div>
  );
}

/** A message's label, and the attempt it is about where a server row says. */
type Said = { label: keyof typeof LABEL_NEWS | null; seq?: number };
/** How many of the messages sent here the status still answers for, oldest dropped first. */
const SAID_KEPT = 100;

function labelsOf(...lists: (readonly ActivityRow[])[]): Map<string, Said> {
  const prompts = lists.flat().filter((r) => r.kind === "user_prompt");
  return new Map(
    prompts.map((r) => [
      r.id,
      {
        label: r.notSent ? "notSent" : r.unconfirmed ? "unconfirmed" : r.outcomeUnknown ? "outcomeUnknown" : null,
        seq: r.promptSeq,
      },
    ]),
  );
}

const LABEL_DISMISS =
  "shrink-0 cursor-pointer text-text-secondary underline-offset-2 hover:text-text-primary hover:underline pointer-coarse:min-h-11 pointer-coarse:px-2";

export function UserMessage() {
  const originPlugin = useAuiState(
    (s) => (s.message.metadata?.custom as { originPlugin?: unknown } | undefined)?.originPlugin,
  );
  const originSession = useAuiState(
    (s) => (s.message.metadata?.custom as { originSession?: unknown } | undefined)?.originSession,
  );
  const notSent = useAuiState((s) => (s.message.metadata?.custom as { notSent?: unknown } | undefined)?.notSent);
  const unconfirmed = useAuiState(
    (s) => (s.message.metadata?.custom as { unconfirmed?: unknown } | undefined)?.unconfirmed,
  );
  const outcomeUnknown = useAuiState(
    (s) => (s.message.metadata?.custom as { outcomeUnknown?: unknown } | undefined)?.outcomeUnknown,
  );
  const labelled = notSent === true || unconfirmed === true || outcomeUnknown === true;
  const sending = useAuiState((s) => (s.message.metadata?.custom as { sending?: unknown } | undefined)?.sending);
  const attachmentsNotKept = useAuiState(
    (s) => (s.message.metadata?.custom as { attachmentsNotKept?: unknown } | undefined)?.attachmentsNotKept,
  );
  const sendFailure = useAuiState(
    (s) => (s.message.metadata?.custom as { sendFailure?: unknown } | undefined)?.sendFailure,
  );
  const messageId = useAuiState((s) => s.message.id);
  const attempt = useAuiState((s) => {
    const seq = (s.message.metadata?.custom as { promptSeq?: unknown } | undefined)?.promptSeq;
    return typeof seq === "number" ? seq : undefined;
  });
  const browserLabel = useAuiState((s) => {
    const label = (s.message.metadata?.custom as { browserLabel?: unknown } | undefined)?.browserLabel;
    return typeof label === "number" || label === null ? label : undefined;
  });
  const dismissLabelled = useContext(DismissLabelledPromptContext);
  const putBack = useContext(PutBackLabelledPromptContext);
  const [putBackBusy, setPutBackBusy] = useState(false);
  // Cards (diff comments, elicitation answers) bring their own chrome.
  const shareBubble = useAuiState((s) => {
    const custom = s.message.metadata?.custom as { diffComments?: unknown; elicitationAnswers?: unknown } | undefined;
    return (
      !custom?.diffComments &&
      !custom?.elicitationAnswers &&
      s.message.content.some((part) => part.type === "image" || part.type === "file")
    );
  });
  // The text parts only: an attachment has nothing to copy as markdown.
  const promptText = useAuiState((s) =>
    s.message.content.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("\n\n"),
  );
  const typedComments = useAuiState(
    (s) => (s.message.metadata?.custom as { diffComments?: unknown } | undefined)?.diffComments,
  );
  // A diff-comments card copies the prompt it shows, as its own Copy prompt does, not a legacy prompt's sentinel.
  const copyText = useMemo(() => {
    const comments = isDiffCommentsCardPayload(typedComments) ? typedComments : parseDiffCommentsSentinel(promptText);
    return comments ? diffCommentsPromptText(comments) : promptText;
  }, [typedComments, promptText]);
  const card = useAuiState((s) => {
    const custom = s.message.metadata?.custom as { diffComments?: unknown; elicitationAnswers?: unknown } | undefined;
    return (
      !!custom?.diffComments ||
      !!custom?.elicitationAnswers ||
      s.message.content.some((part) => part.type === "text" && !!parseDiffCommentsSentinel(part.text))
    );
  });
  const promptActions = useContext(PromptActionsContext);
  const resending = !!promptActions?.resending.includes(messageId);
  const [waited, setWaited] = useState(false);
  useEffect(() => {
    if (!resending) return;
    const timer = setTimeout(() => setWaited(true), SENDING_AGAIN_AFTER_MS);
    return () => {
      clearTimeout(timer);
      setWaited(false);
    };
  }, [resending]);
  const sendingAgain = resending && waited;
  const resendingId = useId();
  const [editBusy, setEditBusy] = useState(false);
  const [, copy] = useCopy();
  const rows = messageActionRows({
    role: "user",
    card,
    label: notSent === true ? "notSent" : labelled ? "unconfirmed" : null,
    canSend: !!promptActions && (notSent !== true || !!putBack),
    sending: sending === true,
    resending,
  });
  const act = (action: MessageAction, root: HTMLElement, at: MessagePress | null) => {
    if (action === "copy") void copy(copyText);
    else if (action === "putBack" && putBack)
      setPutBackBusy(putBack(messageId, attempt, browserLabel, () => setPutBackBusy(false)) === "busy");
    else if (action === "edit" && promptActions)
      setEditBusy(promptActions.edit(messageId, () => setEditBusy(false)) === "busy");
    else if (action === "resend") promptActions?.resend(messageId);
    else if (action === "select") selectMessageText(root, at);
  };
  const { rootRef, rootProps, menu } = useMessageMenu(rows, act);
  const parts = <MessagePrimitive.Parts components={{ Text: UserText, Image: UserImage, File: UserFile }} />;
  return (
    <MessagePrimitive.Root
      ref={rootRef}
      {...rootProps}
      aria-describedby={sendingAgain ? resendingId : undefined}
      className={`group mt-4 flex flex-col items-end gap-1 ${PRESSING}`}
    >
      {menu}
      <MessageTime />
      {labelled && (
        // Reversed so the label stays flush right with Dismiss before it, and is read first. A label too wide to share
        // its line wraps Dismiss under it, still at the right.
        <div className="flex max-w-full flex-row-reverse flex-wrap items-baseline gap-x-2 gap-y-1 text-meta">
          {notSent === true ? (
            <div data-testid="user-message-not-sent" className="text-status-error-text">
              Not sent
            </div>
          ) : (
            <div
              data-testid={unconfirmed === true ? "user-message-unconfirmed" : "user-message-outcome-unknown"}
              className="min-w-0 text-status-warning-text text-right"
            >
              {unconfirmed === true ? UNCONFIRMED_SEND : OUTCOME_UNKNOWN}
            </div>
          )}
          {notSent === true && putBack && (
            <button
              type="button"
              onClick={() =>
                setPutBackBusy(putBack(messageId, attempt, browserLabel, () => setPutBackBusy(false)) === "busy")
              }
              aria-label="Put this unsent message back in the message box"
              className={LABEL_DISMISS}
            >
              Put back
            </button>
          )}
          {dismissLabelled && (
            <button
              type="button"
              onClick={() => dismissLabelled(messageId, attempt, browserLabel)}
              aria-label={
                notSent === true
                  ? "Dismiss this unsent message"
                  : unconfirmed === true
                    ? "Dismiss this unconfirmed message"
                    : "Dismiss this unknown outcome"
              }
              className={LABEL_DISMISS}
            >
              Dismiss
            </button>
          )}
        </div>
      )}
      {labelled && notSent === true && putBack && (
        // Mounted with the row, so the reason is announced when a press finds the message box in use.
        <div
          data-testid="user-message-put-back-status"
          role="status"
          className="text-meta text-text-secondary text-right"
        >
          {putBackBusy && "Empty the message box to put this back"}
        </div>
      )}
      {!labelled && promptActions && (
        // Out of the flow while empty, so every prompt doesn't gain a gap; mounted so a refusal is announced.
        <div
          data-testid="user-message-edit-status"
          role="status"
          className={editBusy ? "text-meta text-text-secondary text-right" : "sr-only"}
        >
          {editBusy && "Empty the message box to edit this"}
        </div>
      )}
      {labelled && typeof sendFailure === "string" && (
        <div
          data-testid="user-message-send-failure"
          title={sendFailure}
          className="line-clamp-3 max-w-full text-right text-meta text-text-secondary break-words"
        >
          {sendFailure}
        </div>
      )}
      {typeof attachmentsNotKept === "number" && attachmentsNotKept > 0 && (
        <div data-testid="user-message-attachments-not-kept" className="text-meta text-text-secondary text-right">
          {attachmentsNotKept === 1 ? "1 attachment wasn't kept" : `${attachmentsNotKept} attachments weren't kept`}
        </div>
      )}
      {typeof originPlugin === "string" ? (
        <div data-testid="user-message-origin" className="text-meta text-text-secondary">
          Sent by plugin {originPlugin}
        </div>
      ) : (
        typeof originSession === "string" && (
          <div data-testid="user-message-origin" className="text-meta text-text-secondary">
            Sent by session <SessionLink sessionId={originSession} testId="user-message-origin-link" />
          </div>
        )
      )}
      <SendingAgainContext.Provider value={sendingAgain}>
        {shareBubble ? (
          <div className="acp-copy-host flex max-w-[80%] min-w-0 flex-col items-end">
            <div
              data-testid="user-message-bubble"
              data-message-body
              className="flex max-w-full min-w-0 flex-col gap-1.5 rounded-2xl rounded-br-sm border border-surface-700 bg-surface-800/70 p-1.5 text-sm"
            >
              <SharedBubbleContext.Provider value>{parts}</SharedBubbleContext.Provider>
            </div>
            <CopyRow>
              {promptText.trim() && <CopyMarkdownButton compact source={promptText} label="Copy prompt" />}
            </CopyRow>
          </div>
        ) : (
          parts
        )}
      </SendingAgainContext.Provider>
      {!labelled && promptActions && (
        // Mounted with the row, so the mark is announced once when it shows.
        <div id={resendingId} data-testid="user-message-sending-again" role="status" className="sr-only">
          {sendingAgain && "Sending again"}
        </div>
      )}
    </MessagePrimitive.Root>
  );
}

// A bare <img src> can't carry the auth headers the attachment route requires
// (e.g. the passphrase device-binding header), so route it through the same
// authenticated-fetch-to-blob-URL path artifacts already use.
function UserImage({ image, filename }: { image: string; filename?: string }) {
  const size = useAttachmentSize(image);
  const [pixels, setPixels] = useState<{ width: number; height: number }>();
  const caption = attachmentCaption(pixels, size);
  return (
    <figure data-testid="user-image" className="m-0 flex w-[150px] max-w-full flex-col items-end gap-1 self-end">
      <ArtifactImage
        url={image}
        alt={filename ?? "attachment"}
        expandable
        caption={filename}
        onLoad={(img) => setPixels({ width: img.naturalWidth, height: img.naturalHeight })}
      />
      {(filename || caption) && (
        <figcaption className="flex max-w-full min-w-0 flex-col items-end text-meta leading-tight">
          {filename && <span className="max-w-full truncate text-text-primary">{filename}</span>}
          {caption && <span className="text-text-secondary tabular-nums">{caption}</span>}
        </figcaption>
      )}
    </figure>
  );
}

/** A sent image's byte size, which its message part doesn't hold. */
function useAttachmentSize(url: string) {
  return useAuiState(
    (s) =>
      (s.message.metadata?.custom as { attachmentSizes?: Record<string, number> } | undefined)?.attachmentSizes?.[url],
  );
}

// Documents are not rendered; they open in a new tab through the authenticated fetch.
function UserFile({ data, filename, mimeType }: { data: string; filename?: string; mimeType: string }) {
  return (
    <button
      type="button"
      title={`Open ${mimeType}`}
      className="flex max-w-full cursor-pointer items-center gap-1.5 self-end rounded-md border border-surface-700 bg-surface-900/60 px-2 py-1 text-left text-xs md:text-meta text-text-secondary hover:text-text-primary"
      onClick={() => void openInNewTab(data, filename)}
    >
      <FileText aria-hidden className="h-3.5 w-3.5 shrink-0" />
      <span className="min-w-0 truncate">{filename ?? "attachment"}</span>
    </button>
  );
}

function UserText({ text }: { text: string }) {
  const inSharedBubble = useContext(SharedBubbleContext);
  const typedPayload = useAuiState(
    (s) => (s.message.metadata?.custom as { diffComments?: unknown } | undefined)?.diffComments,
  );
  const answers = useAuiState(
    (s) => (s.message.metadata?.custom as { elicitationAnswers?: unknown } | undefined)?.elicitationAnswers,
  );
  if (isDiffCommentsCardPayload(typedPayload)) {
    return <DiffCommentsUserCard payload={typedPayload} />;
  }
  if (isElicitationAnswersPayload(answers)) {
    return <ElicitationAnswerCard answers={answers} />;
  }
  // Older persisted prompts carry the diff-comments payload as a base64 sentinel.
  const payload = parseDiffCommentsSentinel(text);
  if (payload) {
    return <DiffCommentsUserCard payload={payload} />;
  }
  // `breaks`: the composer is a plain textarea, so a single newline must stay visible.
  if (inSharedBubble) {
    return (
      <div className="min-w-0 px-1.5 py-0.5">
        <Markdown text={text} smooth={false} breaks />
      </div>
    );
  }
  return (
    <div className="acp-copy-host flex max-w-[80%] min-w-0 flex-col items-end">
      <div
        data-testid="user-message-bubble"
        data-message-body
        className="max-w-full min-w-0 rounded-2xl rounded-br-sm border border-surface-700 bg-surface-800/70 px-3 py-1.5 text-sm"
      >
        <Markdown text={text} smooth={false} breaks />
      </div>
      <CopyRow>
        <CopyMarkdownButton compact source={text} label="Copy prompt" />
      </CopyRow>
    </div>
  );
}

export function AssistantMessage() {
  const parts = useAuiState((s) => s.message.content) as readonly MessagePart[];
  const [, copy] = useCopy();
  const act = (action: MessageAction, root: HTMLElement, at: MessagePress | null) => {
    // What the reader sees: the rendered text parts, without tool calls or thinking.
    if (action === "copy") void copy(messageBodyText(root));
    else if (action === "copyMarkdown") void copy(messageToMarkdown(parts, { includeTools: false }));
    else if (action === "select") selectMessageText(root, at);
  };
  const hasText = parts.some((p) => p.type === "text" && p.text?.trim());
  // A reply's image has no full-screen view, so the browser's menu is how it is saved.
  const { rootRef, rootProps, menu } = useMessageMenu(
    hasText ? messageActionRows({ role: "assistant" }) : [],
    act,
    true,
  );
  return (
    <MessagePrimitive.Root
      ref={rootRef}
      {...rootProps}
      className={`acp-copy-host group mt-4 mr-auto w-full ${PRESSING}`}
    >
      {menu}
      <MessageTime />
      <div className="text-sm text-text-primary leading-relaxed">
        <MessagePrimitive.Parts
          components={{ Text: AssistantText, Reasoning: AssistantReasoning, tools: { Override: AssistantToolCall } }}
        />
      </div>
      <MessageCopyMenu />
    </MessagePrimitive.Root>
  );
}

function AssistantText({ text }: { text: string }) {
  // Only the live streaming message smooth-reveals; history renders at once.
  const isRunning = useAuiState((s) => s.message.status?.type === "running");
  const compactionSummary = useAuiState(
    (s) => (s.message.metadata?.custom as { compactionSummary?: unknown } | undefined)?.compactionSummary === true,
  );
  // A lone part is the whole message, and the last part's button lives in the message footer.
  const query = useAui().part.query as { index?: number } | null;
  const partIndex = query?.index ?? -1;
  const ownsFooter = useAuiState((s) => partIndex >= 0 && partIndex < s.message.content.length - 1);
  if (!text) return null;
  if (compactionSummary) {
    return (
      <details className="rounded border border-surface-800 bg-surface-900/40">
        <summary className="cursor-pointer select-none px-3 py-1 text-text-secondary hover:text-text-primary">
          📝 Compaction summary
        </summary>
        <div data-message-body className="px-3 pb-2">
          <Markdown text={text} smooth={false} />
        </div>
      </details>
    );
  }
  return (
    <div className="acp-copy-host">
      <div data-message-body>
        <Markdown text={text} smooth={isRunning} />
      </div>
      {ownsFooter && (
        <div className="acp-copy-reveal flex justify-end">
          <CopyMarkdownButton source={text} label="Copy text as markdown" compact />
        </div>
      )}
    </div>
  );
}

/** Summarized model thinking, collapsed so it never crowds the reply. */
function AssistantReasoning({ text }: { text: string }) {
  if (!text.trim()) return null;
  return (
    <details data-browser-menu className="my-1 rounded border border-surface-800 bg-surface-900/40">
      <summary className="cursor-pointer select-none px-3 py-1 text-text-secondary hover:text-text-primary">
        Thinking
      </summary>
      <div className="max-h-80 overflow-y-auto whitespace-pre-wrap px-3 pb-2 text-text-secondary italic">{text}</div>
    </details>
  );
}

/** assistant-ui tool-call part; AcpRuntime puts `{ content, endedAt?, stopped? }` in `result`. */
interface ToolPart {
  toolCallId: string;
  toolName: string;
  args?: Record<string, unknown>;
  argsText?: string;
  result?: unknown;
  isError?: boolean;
}

// Minted once per tool call so a missing timestamp stays referentially stable across renders.
const TOOL_CALL_TIMES = new Map<string, string>();

function toolCallTimestamp(id: string): string {
  let t = TOOL_CALL_TIMES.get(id);
  if (t === undefined) {
    t = new Date().toISOString();
    TOOL_CALL_TIMES.set(id, t);
  }
  return t;
}

function pickStartedAt(args: Record<string, unknown> | undefined, argsText: string | undefined): string | null {
  for (const o of [args, argsText ? parseJsonObject(argsText) : null]) {
    if (typeof o?._aoe_started_at === "string") return o._aoe_started_at;
  }
  return null;
}

function pickPrompt(args: Record<string, unknown> | undefined, argsText: string | undefined): string | undefined {
  for (const o of [args, argsText ? parseJsonObject(argsText) : null]) {
    if (typeof o?._aoe_prompt === "string") return o._aoe_prompt;
  }
  return undefined;
}

function prettifyToolName(kind: string, args?: Record<string, unknown>): string {
  for (const key of ["_aoe_title", "path", "file_path", "filePath", "command", "cmd", "query", "url"]) {
    const v = args?.[key];
    if (typeof v === "string" && v.length > 0) return v;
  }
  return kind || "tool";
}

function safeStringify(v: unknown): string {
  try {
    return JSON.stringify(v ?? null);
  } catch {
    return "";
  }
}

/** Rebuild the ToolCall and completion row a tool part stands for. Error wins
 *  over stopped; stopped wins over complete. */
function toToolItem(part: ToolPart): { tool: ToolCall; result?: ActivityRow; kind: string } {
  const fallbackAt = toolCallTimestamp(part.toolCallId);
  const res = part.result as
    | { content?: unknown; endedAt?: unknown; stopped?: unknown; output?: ToolOutputBlock[]; outputRedacted?: boolean }
    | null
    | undefined;
  const tool: ToolCall = {
    id: part.toolCallId,
    name: prettifyToolName(part.toolName, part.args),
    kind: part.toolName,
    args_preview: part.argsText ?? safeStringify(part.args ?? null),
    started_at: pickStartedAt(part.args, part.argsText) ?? fallbackAt,
    memory_recall: pickMemoryRecall(part.args, part.argsText),
    tool_presentation: pickToolPresentation(part.args, part.argsText),
    diffs: pickDiffs(part.args, part.argsText),
    prompt: pickPrompt(part.args, part.argsText),
  };
  const result =
    part.result !== undefined
      ? {
          id: `done-${part.toolCallId}`,
          kind: part.isError
            ? ("tool_error" as const)
            : res?.stopped === true
              ? ("tool_stopped" as const)
              : ("tool_complete" as const),
          text: res && typeof res === "object" && "content" in res ? String(res.content ?? "") : "",
          toolCallId: part.toolCallId,
          at: typeof res?.endedAt === "string" ? res.endedAt : fallbackAt,
          output: res?.output,
          outputRedacted: res?.outputRedacted,
        }
      : undefined;
  return { tool, result, kind: part.toolName };
}

interface GroupChild {
  toolCallId: string;
  toolName: string;
  argsText: string;
  result?: {
    content: string;
    endedAt?: string;
    stopped?: boolean;
    output?: ToolOutputBlock[];
    outputRedacted?: boolean;
  };
  isError?: boolean;
}

const childItem = (c: GroupChild) => toToolItem({ ...c, args: parseJsonObject(c.argsText) ?? {} });

/** The synthetic group parts AcpRuntime emits carry `{ children, parent?, async? }` in argsText.
 *  Memoized per payload so a re-render does not re-parse every child. */
function useGroupPayload(argsText?: string) {
  return useMemo(() => {
    const payload = argsText ? parseJsonObject(argsText) : null;
    const children = Array.isArray(payload?.children) ? (payload.children as GroupChild[]).map(childItem) : null;
    const parent = payload?.parent ? childItem(payload.parent as GroupChild) : null;
    return { payload, children, parent };
  }, [argsText]);
}

function AssistantToolGroup({ argsText }: ToolPart) {
  const { payload, children } = useGroupPayload(argsText);
  const thinkingBefore = useMemo(() => {
    const byIndex = new Map<number, string[]>();
    for (const r of Array.isArray(payload?.reasoning) ? (payload.reasoning as GroupReasoning[]) : []) {
      byIndex.set(r.before, [...(byIndex.get(r.before) ?? []), r.text]);
    }
    return new Map(
      [...byIndex].map(([i, texts]) => [
        i,
        <Fragment key={i}>
          {texts.map((text, n) => (
            <AssistantReasoning key={n} text={text} />
          ))}
        </Fragment>,
      ]),
    );
  }, [payload]);
  return <ToolGroupCard items={children ?? []} thinkingBefore={thinkingBefore} />;
}

function AssistantTodoGroup({ argsText }: ToolPart) {
  return <TodoGroupCard items={useGroupPayload(argsText).children ?? []} />;
}

function AssistantSubagent({ argsText }: ToolPart) {
  const { payload, children, parent } = useGroupPayload(argsText);
  if (!parent || !children) return null;
  // An async launch has no inline children; it links to the Background agents panel.
  if (payload?.async) {
    return (
      <>
        <AsyncSubagentCard tool={parent.tool} />
        <WithheldReply result={parent.result} />
      </>
    );
  }
  return <SubagentCard tool={parent.tool} result={parent.result} children={children} />;
}

function AssistantToolCall(props: ToolPart) {
  switch (props.toolName) {
    case TOOL_GROUP_NAME:
      return <AssistantToolGroup {...props} />;
    case TODO_GROUP_NAME:
      return <AssistantTodoGroup {...props} />;
    case SUBAGENT_TASK_NAME:
      return <AssistantSubagent {...props} />;
    default: {
      const { tool, result } = toToolItem(props);
      return <ToolCard tool={tool} result={result} />;
    }
  }
}
