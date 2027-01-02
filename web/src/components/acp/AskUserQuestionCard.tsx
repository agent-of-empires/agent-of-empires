// Inline card for a pending ACP form elicitation (AskUserQuestion and MCP
// elicitations). Submit accepts, Skip declines, Cancel aborts the tool call.
// Validation mirrors the server's, which re-validates anyway.

import { useCallback, useMemo, type ReactNode } from "react";
import { useRequestState, type RequestPhase } from "./requestState";
import { HelpCircle } from "lucide-react";
import {
  otherText,
  type AnswerValue,
  type FormElicitation,
  type ElicitationOption,
  type ElicitationQuestion,
  type ElicitationResolution,
} from "../../lib/acpTypes";
import { OFFLINE_TITLE, useServerDown } from "../../lib/connectionState";
import { isImeComposing } from "../../lib/ime";
import { INPUT } from "../../lib/surfaces";
import {
  PROMPT_CARD,
  PROMPT_CARD_HEADER,
  PROMPT_CHOICE,
  PROMPT_CHOICE_OFF,
  PROMPT_CHOICE_ON,
  PROMPT_ERROR,
  PROMPT_KIND,
  PROMPT_PRIMARY,
  PROMPT_REFUSE,
  PROMPT_SECONDARY,
} from "./promptCard";

interface Props {
  elicitation: FormElicitation;
  canDecide: boolean;
  onResolve: (resolution: ElicitationResolution) => Promise<void>;
}

/** `single` holds free text, the selected value, raw numeric text, or "true"/"false", and "" when unanswered;
 *  `multi` holds multi-select values. */
interface AnswerEntry {
  single: string;
  multi: Set<string>;
}
type AnswerMap = Record<string, AnswerEntry>;

const EMPTY_ENTRY: AnswerEntry = { single: "", multi: new Set<string>() };

function entryFor(answers: AnswerMap, key: string): AnswerEntry {
  return answers[key] ?? EMPTY_ENTRY;
}

const isNumeric = (kind: ElicitationQuestion["kind"]) => kind === "number" || kind === "integer";

function initialAnswers(questions: ElicitationQuestion[]): AnswerMap {
  const out: AnswerMap = {};
  for (const q of questions) {
    const entry: AnswerEntry = { single: "", multi: new Set() };
    const d = q.default;
    if (q.kind === "multi_select") {
      if (Array.isArray(d)) entry.multi = new Set(d);
    } else if (q.kind === "boolean") {
      if (typeof d === "boolean") entry.single = String(d);
    } else if (isNumeric(q.kind)) {
      if (typeof d === "number") entry.single = String(d);
    } else if (typeof d === "string") {
      entry.single = d;
    }
    out[q.field_key] = entry;
  }
  return out;
}

const YES_NO: ElicitationOption[] = [
  { value: "true", label: "Yes" },
  { value: "false", label: "No" },
];

const INPUT_TYPES: Record<string, string> = { email: "email", uri: "url", date: "date", "date-time": "datetime-local" };
const inputTypeFor = (format: string | null | undefined) =>
  format && Object.hasOwn(INPUT_TYPES, format) ? INPUT_TYPES[format]! : "text";

/** Older adapters flattened options to `"<value> — <description>"`; recover the two
 *  tiers from that, but a structured `description` (even empty) wins. */
const OPTION_DESC_SEP = " — ";
function optionParts(opt: ElicitationOption): { label: string; description?: string } {
  const prefix = `${opt.value}${OPTION_DESC_SEP}`;
  if (opt.label.startsWith(prefix) && opt.label.length > prefix.length) {
    return { label: opt.value, description: opt.description ?? opt.label.slice(prefix.length) };
  }
  return { label: opt.label, description: opt.description ?? undefined };
}

const labelOf = (q: ElicitationQuestion) => q.title || q.field_key;

/** Catches obviously malformed known formats; unknown formats are advisory and never block. */
function isValidByFormat(format: string | null | undefined, value: string): boolean {
  switch (format) {
    case "email":
      return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(value);
    case "uri":
      try {
        new URL(value);
        return true;
      } catch {
        return false;
      }
    case "date":
      return /^\d{4}-\d{2}-\d{2}$/.test(value);
    case "date-time":
      return !Number.isNaN(Date.parse(value));
    default:
      return true;
  }
}

function validate(questions: ElicitationQuestion[], answers: AnswerMap): string | null {
  for (const q of questions) {
    const a = entryFor(answers, q.field_key);
    const name = labelOf(q);
    // Only a `__other` text stands in for a required pick.
    const replaceable = questions.some((o) => o.other_for === q.field_key && o.field_key.endsWith("__other"));
    const required = q.required && !(replaceable && otherText(q, questions, (key) => entryFor(answers, key).single));
    if (q.kind === "multi_select") {
      const n = a.multi.size;
      if (required && n === 0) return `Please answer: ${name}`;
      if (q.min_items != null && n > 0 && n < q.min_items) return `Select at least ${q.min_items} for ${name}`;
      if (q.max_items != null && n > q.max_items) return `Select at most ${q.max_items} for ${name}`;
    } else if (isNumeric(q.kind)) {
      const v = a.single.trim();
      if (v === "") {
        if (required) return `Please answer: ${name}`;
        continue;
      }
      const num = Number(v);
      if (!Number.isFinite(num)) return `Enter a valid number for ${name}`;
      if (q.kind === "integer" && !Number.isInteger(num)) return `${name} must be a whole number`;
      if (q.minimum != null && num < q.minimum) return `${name} must be at least ${q.minimum}`;
      if (q.maximum != null && num > q.maximum) return `${name} must be at most ${q.maximum}`;
    } else {
      const v = a.single;
      if (required && v.trim() === "") return `Please answer: ${name}`;
      if (q.kind === "free_text" && v !== "") {
        if (!isValidByFormat(q.format, v)) return `${name} is not a valid ${q.format}`;
        const len = [...v].length;
        if (q.min_length != null && len < q.min_length) return `${name} must be at least ${q.min_length} characters`;
        if (q.max_length != null && len > q.max_length) return `${name} must be at most ${q.max_length} characters`;
        if (q.pattern) {
          try {
            if (!new RegExp(q.pattern).test(v)) return `${name} does not match the required format`;
          } catch {
            // Like the server, an invalid regex is no constraint.
          }
        }
      }
    }
  }
  return null;
}

function toResolution(questions: ElicitationQuestion[], answers: AnswerMap): ElicitationResolution {
  const payload: Record<string, AnswerValue> = {};
  for (const q of questions) {
    const a = entryFor(answers, q.field_key);
    if (q.kind === "multi_select") {
      if (a.multi.size > 0) payload[q.field_key] = [...a.multi];
    } else if (isNumeric(q.kind)) {
      const v = a.single.trim();
      if (v !== "") payload[q.field_key] = Number(v);
    } else if (q.kind === "boolean") {
      if (a.single !== "") payload[q.field_key] = a.single === "true";
    } else if (a.single.trim() !== "") {
      payload[q.field_key] = a.single;
    }
  }
  return { action: "accept", answers: payload };
}

export function AskUserQuestionCard({ elicitation, canDecide, onResolve }: Props) {
  const offline = useServerDown();
  const [phase, setPhase] = useRequestState<RequestPhase>(elicitation.nonce, "phase", () => "pending");
  const [answers, setAnswers] = useRequestState<AnswerMap>(elicitation.nonce, "answers", () =>
    initialAnswers(elicitation.questions),
  );
  const [error, setError] = useRequestState<string | null>(elicitation.nonce, "error", () => null);

  const setSingle = useCallback(
    (field: string, value: string) => {
      setError(null);
      setAnswers((prev) => ({ ...prev, [field]: { ...entryFor(prev, field), single: value } }));
    },
    [setAnswers, setError],
  );

  const toggleMulti = useCallback(
    (field: string, value: string) => {
      setError(null);
      setAnswers((prev) => {
        const prevEntry = entryFor(prev, field);
        const multi = new Set(prevEntry.multi);
        if (multi.has(value)) multi.delete(value);
        else multi.add(value);
        return { ...prev, [field]: { ...prevEntry, multi } };
      });
    },
    [setAnswers, setError],
  );

  const run = useCallback(
    async (resolution: ElicitationResolution) => {
      if (!canDecide || offline || phase === "submitting") return;
      setPhase("submitting");
      try {
        await onResolve(resolution);
      } catch {
        setPhase("rolled-back");
      }
    },
    [onResolve, canDecide, offline, phase, setPhase],
  );

  const submit = useCallback(() => {
    const msg = validate(elicitation.questions, answers);
    if (msg) {
      setError(msg);
      return;
    }
    setError(null);
    void run(toResolution(elicitation.questions, answers));
  }, [elicitation.questions, answers, run, setError]);

  const disabled = !canDecide || offline || phase === "submitting";

  const field = (q: ElicitationQuestion, other?: ReactNode) => (
    <QuestionField
      key={q.field_key}
      question={q}
      single={entryFor(answers, q.field_key).single}
      multi={entryFor(answers, q.field_key).multi}
      disabled={disabled}
      onSetSingle={(v) => setSingle(q.field_key, v)}
      onToggleMulti={(v) => toggleMulti(q.field_key, v)}
    >
      {other}
    </QuestionField>
  );

  return (
    <form
      className={`${PROMPT_CARD} border-surface-700/50 bg-surface-850`}
      role="alertdialog"
      data-nonce={elicitation.nonce}
      aria-label="Question from the agent"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        submit();
      }}
    >
      <div className={PROMPT_CARD_HEADER}>
        <HelpCircle className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        <span className={PROMPT_KIND}>Question</span>
        {elicitation.title && (
          <span className="min-w-0 flex-1 truncate text-xs md:text-meta text-text-secondary">{elicitation.title}</span>
        )}
      </div>

      <div className="flex flex-col gap-4 px-3 py-3">
        <p className="whitespace-pre-wrap break-words text-[13px] md:text-body text-text-primary">
          {elicitation.message}
        </p>
        {elicitation.description && (
          <p className="whitespace-pre-wrap break-words text-meta text-text-secondary">{elicitation.description}</p>
        )}
        {elicitation.questions
          .filter((q) => q.other_for == null)
          .map((q) => {
            const other = elicitation.questions.find((o) => o.other_for === q.field_key);
            return field(q, other && <div className="mt-2 pl-3">{field(other)}</div>);
          })}
      </div>

      {error && <p className={`${PROMPT_ERROR} pb-1`}>{error}</p>}
      {phase === "rolled-back" && <p className={`${PROMPT_ERROR} pb-1`}>Could not submit response. Try again.</p>}
      {offline && <p className={`${PROMPT_ERROR} pb-1`}>{OFFLINE_TITLE}</p>}

      <div className="flex items-stretch gap-1.5 border-t border-surface-700/40 p-2">
        <button
          type="submit"
          className={`${PROMPT_PRIMARY} flex-1 ${phase === "submitting" ? "opacity-70 cursor-wait" : disabled ? "opacity-60" : ""}`}
          disabled={disabled}
        >
          {phase === "submitting" ? "Submitting…" : "Submit"}
        </button>
        <button
          type="button"
          className={`${PROMPT_SECONDARY} disabled:opacity-60`}
          disabled={disabled}
          onClick={() => void run({ action: "decline" })}
          title="Skip this question; the agent continues without an answer"
        >
          Skip
        </button>
        <button
          type="button"
          className={`${PROMPT_REFUSE} disabled:opacity-60`}
          disabled={disabled}
          onClick={() => void run({ action: "cancel" })}
          title="Cancel the agent's tool call"
        >
          Cancel
        </button>
      </div>
    </form>
  );
}

function QuestionField({
  question,
  single,
  multi,
  disabled,
  onSetSingle,
  onToggleMulti,
  children,
}: {
  question: ElicitationQuestion;
  single: string;
  multi: Set<string>;
  disabled: boolean;
  onSetSingle: (value: string) => void;
  onToggleMulti: (value: string) => void;
  /** The question's "Other" box. */
  children?: ReactNode;
}) {
  const groupName = useMemo(() => `elicit-${question.field_key}`, [question.field_key]);
  const options = question.kind === "boolean" ? YES_NO : question.options;
  const inputClass = INPUT;

  return (
    <fieldset className="min-w-0 border-0 p-0">
      {question.title && (
        <legend className="mb-1 text-[13px] md:text-body font-medium text-text-primary">
          {question.title}
          {question.required && <span className="ml-1 text-status-error-text">*</span>}
        </legend>
      )}
      {question.description && (
        <p className="mb-1.5 whitespace-pre-wrap break-words text-meta text-text-secondary">{question.description}</p>
      )}

      {isNumeric(question.kind) ? (
        <input
          type="number"
          className={inputClass}
          placeholder="Enter a number"
          value={single}
          step={question.kind === "integer" ? "1" : "any"}
          min={question.minimum ?? undefined}
          max={question.maximum ?? undefined}
          disabled={disabled}
          onChange={(e) => onSetSingle(e.target.value)}
        />
      ) : question.kind === "free_text" && !question.format ? (
        <textarea
          className={`${inputClass} resize-y`}
          rows={3}
          placeholder="Type your answer"
          value={single}
          maxLength={question.max_length ?? undefined}
          disabled={disabled}
          onChange={(e) => onSetSingle(e.target.value)}
          onKeyDown={(e) => {
            if (e.key !== "Enter" || e.shiftKey || isImeComposing(e)) return;
            e.preventDefault();
            e.currentTarget.form?.requestSubmit();
          }}
        />
      ) : question.kind === "free_text" ? (
        <input
          type={inputTypeFor(question.format)}
          className={inputClass}
          placeholder="Type your answer"
          value={single}
          maxLength={question.max_length ?? undefined}
          disabled={disabled}
          onChange={(e) => onSetSingle(e.target.value)}
        />
      ) : (
        <div className="flex flex-col gap-1">
          {options.map((opt) => {
            const isMulti = question.kind === "multi_select";
            const checked = isMulti ? multi.has(opt.value) : single === opt.value;
            const { label, description } = optionParts(opt);
            return (
              <div key={opt.value}>
                <label
                  className={[
                    `flex items-start gap-2 px-2.5 py-1.5 text-[13px] md:text-body ${PROMPT_CHOICE}`,
                    checked ? PROMPT_CHOICE_ON : PROMPT_CHOICE_OFF,
                    disabled ? "cursor-not-allowed opacity-60" : "",
                  ].join(" ")}
                >
                  <input
                    type={isMulti ? "checkbox" : "radio"}
                    name={isMulti ? undefined : groupName}
                    className="mt-0.5 accent-brand-600"
                    checked={checked}
                    disabled={disabled}
                    onChange={() => (isMulti ? onToggleMulti(opt.value) : onSetSingle(opt.value))}
                  />
                  <span className="min-w-0 break-words">
                    <span className={description ? "font-medium" : undefined}>{label}</span>
                    {description && <span className="block text-meta text-text-secondary">{description}</span>}
                  </span>
                </label>
                {opt.preview && (
                  <details className="mt-1 ml-6 text-meta text-text-secondary">
                    <summary className="cursor-pointer">Preview</summary>
                    <pre className="mt-1 max-h-64 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-surface-700/50 bg-surface-950 p-2 font-mono">
                      {opt.preview}
                    </pre>
                  </details>
                )}
              </div>
            );
          })}
          {((question.kind === "boolean" && !question.required) ||
            (children && (question.kind === "boolean" || question.kind === "single_select"))) &&
            single !== "" && (
              <button
                type="button"
                className="self-start text-meta text-text-secondary underline max-md:py-3"
                disabled={disabled}
                onClick={(e) => {
                  // This button goes away with the answer, so keep focus in the question.
                  e.currentTarget.closest("fieldset")?.querySelector("input")?.focus();
                  onSetSingle("");
                }}
              >
                Clear answer
              </button>
            )}
        </div>
      )}
      {children}
    </fieldset>
  );
}
