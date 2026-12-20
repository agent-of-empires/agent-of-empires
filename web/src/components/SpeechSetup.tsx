import { useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { Check, ChevronRight } from "lucide-react";

import {
  connectSpeech,
  fetchSpeech,
  fetchSpeechModels,
  forgetSpeech,
  type SpeechConnectRequest,
  type SpeechConnection,
  type SpeechSignIn,
  type SpeechStatus,
} from "../lib/api";
import { writeClipboard } from "../lib/clipboard";
import {
  BUTTON_DANGER_GHOST_SM,
  BUTTON_PRIMARY,
  BUTTON_SECONDARY,
  CARD,
  CHOICE,
  CHOICE_SELECTED,
  CODE_BLOCK,
  FIELD_HINT,
  FIELD_LABEL,
  INPUT,
  SECTION_HEADING,
} from "../lib/surfaces";

const GUIDES = {
  mac: {
    label: "Mac",
    note: "In a terminal on the Mac that runs aoe. It downloads 2.5 GB once; aoe then finds it by itself.",
    command: `brew install llama.cpp
llama-server -hf ggml-org/Qwen3-ASR-1.7B-GGUF:Q8_0 \\
  --alias qwen3-asr --host 127.0.0.1 --port 8090`,
  },
  linux: {
    label: "Linux with NVIDIA",
    note: "In a terminal on that computer. Only your Tailscale network can reach it. Then type its name above.",
    command: `ip=$(tailscale ip -4)
docker run -d --name speech --restart unless-stopped \\
  --gpus all -e HF_HOME=/models -v speech-models:/models \\
  -p "\${ip:?}":8090:8080 \\
  ghcr.io/ggml-org/llama.cpp:server-cuda \\
  -hf ggml-org/Qwen3-ASR-1.7B-GGUF:Q8_0 \\
  --alias qwen3-asr --host 0.0.0.0 --port 8080`,
  },
};

const TAB =
  "h-8 max-md:h-10 rounded-md px-2 text-[13px] md:text-body text-text-secondary cursor-pointer transition-colors aria-pressed:bg-surface-700 aria-pressed:text-text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

function Tabs<T extends string>({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: readonly (readonly [T, string])[];
  value: T;
  onChange: (value: T) => void;
}) {
  return (
    <div role="group" aria-label={label} className="flex gap-1 rounded-lg bg-surface-950 p-1 [&>button]:flex-1">
      {options.map(([id, text]) => (
        <button key={id} type="button" aria-pressed={value === id} onClick={() => onChange(id)} className={TAB}>
          {text}
        </button>
      ))}
    </div>
  );
}

function Fold({
  label,
  onToggle,
  children,
}: {
  label: string;
  onToggle?: (open: boolean) => void;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  return (
    <div className="space-y-2">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => {
          onToggle?.(!open);
          setOpen(!open);
        }}
        className="inline-flex min-h-8 max-md:min-h-11 items-center gap-1.5 rounded-md text-[14px] md:text-body text-text-secondary hover:text-text-primary cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
      >
        <ChevronRight size={14} aria-hidden className={open ? "rotate-90" : undefined} />
        {label}
      </button>
      {open && children}
    </div>
  );
}

function RunGuide() {
  const [system, setSystem] = useState<keyof typeof GUIDES>("mac");
  const [copied, setCopied] = useState(false);
  const { note, command } = GUIDES[system];
  return (
    <div className={`${CARD} space-y-3 py-3`}>
      <Tabs
        label="Computer"
        options={[
          ["mac", GUIDES.mac.label],
          ["linux", GUIDES.linux.label],
        ]}
        value={system}
        onChange={(next) => {
          setSystem(next);
          setCopied(false);
        }}
      />
      <p className={FIELD_HINT}>{note}</p>
      <pre className={`${CODE_BLOCK} whitespace-pre-wrap break-words`}>{command}</pre>
      <button type="button" className={BUTTON_SECONDARY} onClick={() => void writeClipboard(command).then(setCopied)}>
        {copied ? "Copied" : "Copy"}
      </button>
    </div>
  );
}

/** A locked form drops the keyboard focus; this puts it back once the form is open again. */
function useBusy() {
  const [busy, setBusy] = useState(false);
  const focused = useRef<HTMLElement | null>(null);
  const change = (next: boolean) => {
    if (next) focused.current = document.activeElement as HTMLElement | null;
    flushSync(() => setBusy(next));
    if (!next && document.activeElement === document.body) focused.current?.focus();
  };
  return [busy, change] as const;
}

const shortAddress = (address: string) => address.replace(/^https?:\/\//, "");

function Working({
  connection,
  cloudName,
  seconds,
  readOnly,
  onChange,
  onSaved,
  onForgotten,
}: {
  connection: SpeechConnection;
  /** Unset for an own server. */
  cloudName: string | undefined;
  seconds: number | null;
  readOnly: boolean;
  onChange: () => void;
  onSaved: (connection: SpeechConnection, seconds: number) => void;
  onForgotten: () => void;
}) {
  /** Null when they could not be loaded. */
  const [models, setModels] = useState<string[] | null>();
  const [busy, setBusy] = useBusy();
  const [error, setError] = useState<string | null>(null);
  const modelId = useId();
  const own = connection.provider === "own";
  const where = own ? `on ${shortAddress(connection.address)}` : `at ${cloudName ?? connection.provider}`;
  const pickModel = async (model: string) => {
    setError(null);
    setBusy(true);
    const result = await connectSpeech({ provider: connection.provider, address: connection.address, model });
    setBusy(false);
    if (result.ok) onSaved(result.connection, result.seconds);
    else setError(explain(result.code, result.message));
  };
  const forget = async () => {
    setError(null);
    setBusy(true);
    const result = await forgetSpeech();
    setBusy(false);
    if (result.ok) onForgotten();
    else setError(explain(result.code, result.message));
  };
  return (
    <fieldset disabled={busy} className="min-w-0 space-y-2">
      <div role="status" className={`${CARD} flex items-center gap-3 py-3`}>
        <Check size={16} aria-hidden className="shrink-0 text-status-running" />
        <div className="min-w-0 flex-1">
          <div className="text-[15px] md:text-sm text-text-primary">{seconds === null ? "Set up" : "Working"}</div>
          <div className={`${FIELD_HINT} break-words`}>
            {connection.model} {where}
            {seconds !== null && `, answers in ${seconds.toFixed(1)} s`}
          </div>
        </div>
        {!readOnly && (
          <button type="button" className={BUTTON_SECONDARY} onClick={onChange}>
            Change
          </button>
        )}
      </div>
      {!readOnly && (
        <Fold label="More" onToggle={(open) => open && own && void fetchSpeechModels().then(setModels)}>
          <div className="space-y-3">
            {own && (
              <div>
                <label htmlFor={modelId} className={FIELD_LABEL}>
                  Model
                </label>
                <select
                  id={modelId}
                  className={INPUT}
                  value={connection.model}
                  disabled={!models}
                  onChange={(e) => void pickModel(e.target.value)}
                >
                  {[...new Set([connection.model, ...(models ?? [])])].map((model) => (
                    <option key={model}>{model}</option>
                  ))}
                </select>
                <Problem text={models === null ? "The models could not be loaded." : null} />
              </div>
            )}
            <button type="button" className={BUTTON_DANGER_GHOST_SM} onClick={() => void forget()}>
              Remove this connection
            </button>
          </div>
        </Fold>
      )}
      <Problem text={error} />
    </fieldset>
  );
}

function Problem({ text }: { text: string | null }) {
  return text ? (
    <p role="alert" className="pt-1.5 text-[13px] md:text-body text-status-error-text">
      {text}
    </p>
  ) : null;
}

/** The Daemon words what went wrong with the Speech server, the same for every Client. */
function explain(code: string | null, message: string | null): string {
  if (code === "elevation_required") return "Confirm your passphrase, then try again.";
  if (code === null) return "Could not reach the Daemon.";
  return message ?? "That did not work.";
}

/** Connects aoe to a Speech server: own or cloud, then one field. The Daemon finds out the rest. */
export function SpeechSetup({ readOnly = false, onConnected }: { readOnly?: boolean; onConnected?: () => void }) {
  const [status, setStatus] = useState<SpeechStatus | null>(null);
  const [failed, setFailed] = useState(false);
  const [seconds, setSeconds] = useState<number | null>(null);
  const [changing, setChanging] = useState(false);
  const [where, setWhere] = useState<"own" | "cloud" | null>(null);
  const [cloud, setCloud] = useState<string | null>(null);
  const [address, setAddress] = useState("");
  const [key, setKey] = useState("");
  const [other, setOther] = useState<{ kind: "basic" | "header"; name: string; secret: string } | null>(null);
  const [needsSignIn, setNeedsSignIn] = useState(false);
  const [busy, setBusy] = useBusy();
  const [error, setError] = useState<string | null>(null);
  const addressId = useId();
  const keyId = useId();

  useEffect(() => {
    let live = true;
    void fetchSpeech().then((next) => {
      if (!live) return;
      const known = next === "refused" ? null : next;
      setStatus(known);
      setFailed(!known);
    });
    return () => {
      live = false;
    };
  }, []);

  if (!status) {
    return <p className="text-sm text-text-secondary">{failed ? "Could not load this page." : "Loading..."}</p>;
  }

  const saved = (connection: SpeechConnection, took: number) => {
    setStatus({ ...status, connection });
    setSeconds(took);
    setChanging(false);
    setKey("");
    setOther(null);
    setNeedsSignIn(false);
    onConnected?.();
  };
  const restart = () => {
    setError(null);
    setNeedsSignIn(false);
    setKey("");
    setOther(null);
  };

  const connect = async (request: SpeechConnectRequest) => {
    setBusy(true);
    setError(null);
    const result = await connectSpeech(request);
    setBusy(false);
    if (result.ok) return saved(result.connection, result.seconds);
    if (result.code === "speech_sign_in_refused") {
      setNeedsSignIn(true);
      setError(request.sign_in ? explain(result.code, result.message) : null);
    } else {
      setError(explain(result.code, result.message));
    }
  };

  const signIn = (): SpeechSignIn | undefined => {
    if (other?.kind === "basic") return { kind: "basic", user: other.name, password: other.secret };
    if (other?.kind === "header") return { kind: "header", name: other.name, value: other.secret };
    return key.trim() ? { kind: "key", key: key.trim() } : undefined;
  };
  const provider = status.cloud_providers.find((p) => p.id === cloud) ?? status.cloud_providers[0];
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const sign_in = signIn();
    void connect(
      where === "own"
        ? { provider: "own", address: address.trim(), sign_in }
        : { provider: provider?.id ?? "", sign_in },
    );
  };

  const heading = <h3 className={SECTION_HEADING}>Who turns your speech into text?</h3>;
  if (status.connection && !changing) {
    return (
      <div className="space-y-2.5">
        {heading}
        <Working
          connection={status.connection}
          cloudName={status.cloud_providers.find((p) => p.id === status.connection!.provider)?.name}
          seconds={seconds}
          readOnly={readOnly}
          onSaved={saved}
          onChange={() => {
            restart();
            setWhere(status.connection!.provider === "own" ? "own" : "cloud");
            setCloud(status.connection!.provider === "own" ? null : status.connection!.provider);
            setAddress(status.connection!.provider === "own" ? status.connection!.address : "");
            setChanging(true);
          }}
          onForgotten={() => {
            restart();
            setStatus({ ...status, connection: null });
            setWhere(null);
            setAddress("");
          }}
        />
      </div>
    );
  }
  if (readOnly) {
    return (
      <div className="space-y-2.5">
        {heading}
        <p className={FIELD_HINT}>Nothing is set up, and this Daemon is read-only.</p>
      </div>
    );
  }

  const local = needsSignIn || changing ? null : status.local_server;
  const connectButton = (ready: boolean, main = true) => (
    <button type="submit" disabled={!ready} className={main ? BUTTON_PRIMARY : BUTTON_SECONDARY}>
      {busy ? "Checking…" : "Connect"}
    </button>
  );
  const keyField = (label: string) => (
    <div>
      <label htmlFor={keyId} className={FIELD_LABEL}>
        {label}
      </label>
      <div className="flex gap-2">
        <input
          id={keyId}
          type="password"
          autoComplete="off"
          className={INPUT}
          value={key}
          placeholder="Paste the key"
          onChange={(e) => setKey(e.target.value)}
        />
        {!other && connectButton(!!key.trim())}
      </div>
      <Problem text={error} />
    </div>
  );

  return (
    <form onSubmit={submit}>
      <fieldset disabled={busy} className="min-w-0 space-y-4">
        {heading}
        <div className="grid gap-2 md:grid-cols-2">
          {(
            [
              ["own", "My own server", "Private. Runs on one of your computers."],
              ["cloud", "Cloud", "Quickest start. Needs an account; recordings go to the provider."],
            ] as const
          ).map(([id, title, text]) => (
            <button
              key={id}
              type="button"
              aria-pressed={where === id}
              onClick={() => {
                setWhere(id);
                restart();
              }}
              className={`${where === id ? CHOICE_SELECTED : CHOICE} cursor-pointer`}
            >
              <span className="block text-[15px] md:text-sm font-medium text-text-primary">{title}</span>
              <span className={`block ${FIELD_HINT}`}>{text}</span>
            </button>
          ))}
        </div>

        {where === "cloud" && provider && (
          <>
            <Tabs
              label="Provider"
              options={status.cloud_providers.map((p) => [p.id, p.name] as const)}
              value={provider.id}
              onChange={(next) => {
                setCloud(next);
                restart();
              }}
            />
            {keyField("Key")}
            <p className={FIELD_HINT}>
              You get one at {provider.keys_at}. It stays on aoe&apos;s computer. Speech before a pause is billed twice:
              in pieces while you speak, then whole at Stop for a better text.
              {provider.id === "elevenlabs" &&
                " ElevenLabs charges about a quarter more, since aoe also sends it words to expect."}
            </p>
          </>
        )}

        {where === "own" && (
          <>
            {local && (
              <div className={`${CARD} flex items-center justify-between gap-3 py-2.5`}>
                <span className="text-[15px] md:text-sm text-text-primary">Found one on aoe&apos;s computer</span>
                <button
                  type="button"
                  className={BUTTON_PRIMARY}
                  onClick={() => {
                    setAddress(local);
                    void connect({ provider: "own", address: local });
                  }}
                >
                  {busy ? "Checking…" : "Use it"}
                </button>
              </div>
            )}
            <div>
              <label htmlFor={addressId} className={FIELD_LABEL}>
                {local ? "Or its address" : "Address"}
              </label>
              <div className="flex gap-2">
                <input
                  id={addressId}
                  className={INPUT}
                  value={address}
                  placeholder="my-desktop"
                  autoCapitalize="off"
                  autoCorrect="off"
                  spellCheck={false}
                  onChange={(e) => {
                    setAddress(e.target.value);
                    restart();
                  }}
                />
                {!needsSignIn && connectButton(!!address.trim(), !local)}
              </div>
              {!needsSignIn && <Problem text={error} />}
            </div>
            {needsSignIn ? (
              <>
                {!other && keyField("This server wants a key")}
                <Fold
                  label="More ways to sign in"
                  onToggle={(open) => {
                    setError(null);
                    setOther(open ? { kind: "basic", name: "", secret: "" } : null);
                  }}
                >
                  {other && (
                    <div className="space-y-2">
                      <Tabs
                        label="Sign-in"
                        options={[
                          ["basic", "User name and password"],
                          ["header", "Own header"],
                        ]}
                        value={other.kind}
                        onChange={(kind) => setOther({ kind, name: "", secret: "" })}
                      />
                      <input
                        className={INPUT}
                        autoComplete="off"
                        aria-label={other.kind === "basic" ? "User name" : "Header name"}
                        placeholder={other.kind === "basic" ? "User name" : "Header name"}
                        value={other.name}
                        onChange={(e) => setOther({ ...other, name: e.target.value })}
                      />
                      <input
                        className={INPUT}
                        type="password"
                        autoComplete="off"
                        aria-label={other.kind === "basic" ? "Password" : "Header value"}
                        placeholder={other.kind === "basic" ? "Password" : "Header value"}
                        value={other.secret}
                        onChange={(e) => setOther({ ...other, secret: e.target.value })}
                      />
                      <Problem text={error} />
                      {connectButton(!!other.name.trim() && !!other.secret)}
                    </div>
                  )}
                </Fold>
              </>
            ) : (
              <Fold label="How do I run one?">
                <RunGuide />
              </Fold>
            )}
          </>
        )}

        {changing && (
          <button type="button" className={BUTTON_SECONDARY} onClick={() => setChanging(false)}>
            Keep the old one
          </button>
        )}
      </fieldset>
    </form>
  );
}
