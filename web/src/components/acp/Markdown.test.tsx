// @vitest-environment jsdom
// The assistant-ui primitive needs a message context, so it is mocked; the wrapper's
// config and each captured override component are tested directly. Line-break
// semantics render the same remark chain through react-markdown.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import ReactMarkdown from "react-markdown";

import type { FileRefSession } from "../../lib/fileRef";

const { shikiThemeRef, renderCodeInPrimitive } = vi.hoisted(() => ({
  shikiThemeRef: { current: { theme: "vitesse-dark", appearance: "dark" } },
  renderCodeInPrimitive: { current: null as { language: string; code: string } | null },
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => shikiThemeRef.current,
}));

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: vi.fn((): string | undefined => undefined),
  highlightSnippet: vi.fn().mockResolvedValue("<pre><code>highlighted</code></pre>"),
}));

interface PrimitiveCall {
  text: string;
  smooth: boolean;
  remarkPlugins: unknown[];
  components: Record<string, React.ComponentType<Record<string, unknown>>>;
}

const primitiveCalls: PrimitiveCall[] = [];

vi.mock("@assistant-ui/react-markdown", () => ({
  MarkdownTextPrimitive: (props: {
    preprocess: () => string;
    smooth?: boolean;
    remarkPlugins?: unknown[];
    className?: string;
    components?: PrimitiveCall["components"];
  }) => {
    const text = props.preprocess();
    primitiveCalls.push({
      text,
      smooth: !!props.smooth,
      remarkPlugins: props.remarkPlugins ?? [],
      components: props.components ?? {},
    });
    const SyntaxHighlighter = props.components?.SyntaxHighlighter;
    return (
      <div data-testid="markdown-primitive" className={props.className}>
        {renderCodeInPrimitive.current && SyntaxHighlighter ? (
          <SyntaxHighlighter {...renderCodeInPrimitive.current} />
        ) : (
          <ReactMarkdown remarkPlugins={props.remarkPlugins as never} components={props.components as never}>
            {text}
          </ReactMarkdown>
        )}
      </div>
    );
  },
}));

vi.mock("../../lib/clipboard", () => ({
  writeClipboard: vi.fn().mockResolvedValue(true),
}));

import { Markdown, remarkPluginsFor } from "./Markdown";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { highlightSnippet, peekHighlight } from "../../lib/snippetHighlighter";
import { writeClipboard } from "../../lib/clipboard";
import type { SyntaxHighlighterProps } from "@assistant-ui/react-markdown";
import { renderWithLateResolution } from "../../__tests__/lateResolution";

beforeEach(() => {
  primitiveCalls.length = 0;
});

afterEach(() => {
  cleanup();
});

/** The override the wrapper registers under `key`. */
function override<P>(key: string): React.ComponentType<P> {
  render(<Markdown text="x" />);
  return primitiveCalls.at(-1)!.components[key] as unknown as React.ComponentType<P>;
}

function renderIn(node: React.ReactNode, ctx: Parameters<typeof AcpFileRefContext.Provider>[0]["value"] = {}) {
  return render(<AcpFileRefContext.Provider value={ctx}>{node}</AcpFileRefContext.Provider>);
}

function click(el: Element) {
  const event = new MouseEvent("click", { bubbles: true, cancelable: true });
  fireEvent(el, event);
  return event;
}

describe("remark line breaks", () => {
  const renderMd = (text: string, breaks: boolean) =>
    render(<ReactMarkdown remarkPlugins={remarkPluginsFor(breaks)}>{text}</ReactMarkdown>).container;

  it.each([
    ["line a\nline b\nline c", false, 0, 1],
    ["line a\nline b\nline c", true, 2, 1],
    ["para one\n\npara two", true, 0, 2],
  ])("%j breaks=%s renders %i <br> in %i paragraphs", (text, breaks, brs, paragraphs) => {
    const container = renderMd(text, breaks);
    expect(container.querySelectorAll("br")).toHaveLength(brs);
    expect(container.querySelectorAll("p")).toHaveLength(paragraphs);
  });
});

describe("anchor override", () => {
  const session: FileRefSession = {
    id: "s1",
    project_path: "/Users/me/repo",
    main_repo_path: null,
    workspace_repos: [],
  };
  const artSession: FileRefSession = {
    id: "sess-1",
    project_path: "/repo",
    main_repo_path: null,
    workspace_repos: [],
    artifact_dir: "/home/u/.aoe/artifacts/sess-1",
  };
  const IN_REPO = "/Users/me/repo/src/app.ts:42";

  it("opens external links in a new tab with a safe rel, preserving props", () => {
    const Anchor = override<React.ComponentPropsWithoutRef<"a">>("a");
    const onOpenFileRef = vi.fn();
    const { container } = renderIn(
      <Anchor href="https://example.com/path" title="t">
        link text
      </Anchor>,
      { onOpenFileRef, fileRefSession: session },
    );
    const a = container.querySelector("a")!;
    expect(a.getAttribute("href")).toBe("https://example.com/path");
    expect(a.getAttribute("title")).toBe("t");
    expect(a.textContent).toBe("link text");
    expect(a.getAttribute("target")).toBe("_blank");
    expect(a.getAttribute("rel")).toBe("noopener noreferrer");
    expect(click(a).defaultPrevented).toBe(false);
    expect(onOpenFileRef).not.toHaveBeenCalled();
  });

  it.each([
    ["without a session", undefined],
    ["inside the session repo", session],
  ])("routes a local file link to the viewer %s", (_label, fileRefSession) => {
    const Anchor = override<React.ComponentPropsWithoutRef<"a">>("a");
    const onOpenFileRef = vi.fn();
    const { container } = renderIn(<Anchor href={IN_REPO}>app.ts</Anchor>, { onOpenFileRef, fileRefSession });
    expect(click(container.querySelector("a")!).defaultPrevented).toBe(true);
    expect(onOpenFileRef).toHaveBeenCalledWith({ path: "/Users/me/repo/src/app.ts", line: 42 });
  });

  // An out-of-repo file the agent touched is reachable from its tool card instead.
  it("renders an out-of-repo path as inert text", () => {
    const Anchor = override<React.ComponentPropsWithoutRef<"a">>("a");
    const onOpenFileRef = vi.fn();
    const { container } = renderIn(<Anchor href="/tmp/codex-agent-views/shot.png">shot.png</Anchor>, {
      onOpenFileRef,
      fileRefSession: session,
    });
    expect(container.querySelector("a")).toBeNull();
    expect(container.querySelector("span.acp-inert-path")?.textContent).toBe("shot.png");
  });

  it.each([
    ["/aoe/artifacts/shot.png", "/api/sessions/sess-1/artifacts/shot.png"],
    ["/home/u/.aoe/artifacts/sess-1/sub/x.png", "/api/sessions/sess-1/artifacts/sub/x.png"],
  ])("maps artifact path %s to the authenticated route", (href, route) => {
    const Anchor = override<React.ComponentPropsWithoutRef<"a">>("a");
    const { container } = renderIn(<Anchor href={href}>x</Anchor>, {
      onOpenFileRef: vi.fn(),
      fileRefSession: artSession,
    });
    expect(container.querySelector("a.acp-artifact-link")?.getAttribute("href")).toBe(route);
  });

  it("img never emits a raw local path as src, and leaves external images alone", () => {
    const Img = override<React.ComponentPropsWithoutRef<"img">>("img");
    const renderImg = (src: string, alt: string) => {
      cleanup();
      return renderIn(<Img src={src} alt={alt} />, { fileRefSession: artSession }).container;
    };
    expect(
      renderImg("/aoe/artifacts/shot.png", "a shot").querySelector('img[src="/aoe/artifacts/shot.png"]'),
    ).toBeNull();
    const inert = renderImg("/tmp/other/x.png", "alt text");
    expect(inert.querySelector("img")).toBeNull();
    expect(inert.querySelector("span.acp-inert-path")?.textContent).toBe("alt text");
    expect(
      renderImg("https://example.com/x.png", "ext").querySelector('img[src="https://example.com/x.png"]'),
    ).not.toBeNull();
  });
});

describe("table copy button", () => {
  beforeEach(() => {
    vi.mocked(writeClipboard).mockClear();
  });

  it("copies the table's markdown without its blockquote prefix, then confirms", async () => {
    const { getByRole } = render(<Markdown text={"> | a |\n> |---|\n> | 1 |"} />);
    fireEvent.click(getByRole("button", { name: "Copy table as markdown" }));
    await waitFor(() => expect(getByRole("button", { name: "Copied" })).toBeTruthy());
    expect(writeClipboard).toHaveBeenCalledWith("| a |\n|---|\n| 1 |");
  });

  it("offers no button on a streaming message until the table's last line is terminated", () => {
    const table = "| a |\n|---|\n| 1 |";
    expect(render(<Markdown text={table} smooth />).queryByRole("button")).toBeNull();
    cleanup();
    expect(render(<Markdown text={`${table}\n`} smooth />).queryByRole("button", { name: /copy table/i })).toBeTruthy();
    cleanup();
    expect(render(<Markdown text={table} />).queryByRole("button", { name: /copy table/i })).toBeTruthy();
  });
});

describe("code block header", () => {
  it.each([
    ["rust", "rust"],
    [undefined, "text"],
  ])("labels language %s and copies the raw source", (language, label) => {
    const Highlighter = override<{ language?: string; code: string }>("SyntaxHighlighter");
    const { container, getByText } = render(<Highlighter language={language} code="alert('hi')" />);
    expect(container.textContent).toContain(label);
    fireEvent.click(getByText("copy"));
    expect(writeClipboard).toHaveBeenCalledWith("alert('hi')");
  });
});

describe("ShikiSyntaxHighlighter stale-content transitions (#3974)", () => {
  function getSyntaxHighlighter(): React.ComponentType<SyntaxHighlighterProps> {
    render(<Markdown text="x" />);
    return primitiveCalls.at(-1)!.components.SyntaxHighlighter as React.ComponentType<SyntaxHighlighterProps>;
  }

  afterEach(() => {
    vi.mocked(highlightSnippet).mockReset();
    vi.mocked(highlightSnippet).mockResolvedValue("<pre><code>highlighted</code></pre>");
    vi.mocked(peekHighlight).mockReset();
    vi.mocked(peekHighlight).mockReturnValue(undefined);
    shikiThemeRef.current = { theme: "vitesse-dark", appearance: "dark" };
    renderCodeInPrimitive.current = null;
  });

  it("keeps the most recent cached theme (not an older mount-time theme) while a third theme is pending", async () => {
    vi.mocked(peekHighlight).mockImplementation((_code, opts) => {
      if (opts?.theme === "vitesse-dark") return '<pre class="shiki">theme A</pre>';
      if (opts?.theme === "github-dark") return '<pre class="shiki">theme B</pre>';
      return undefined;
    });
    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });
    const Comp = getSyntaxHighlighter();

    const { container, rerender } = render(<Comp language="rust" code="fn main() {}" />);
    expect(container.textContent).toContain("theme A");

    shikiThemeRef.current = { theme: "github-dark", appearance: "dark" };
    rerender(<Comp language="rust" code="fn main() {}" />);
    expect(container.textContent).toContain("theme B");

    shikiThemeRef.current = { theme: "vitesse-light", appearance: "light" };
    rerender(<Comp language="rust" code="fn main() {}" />);
    await started.promise;
    expect(container.textContent).toContain("theme B");
    expect(container.textContent).not.toContain("theme A");

    pending.resolve('<pre class="shiki">theme C</pre>');
    await waitFor(() => {
      expect(container.textContent).toContain("theme C");
    });
  });

  it("ignores a late resolution from a superseded request (pending A → committed B → late A)", async () => {
    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });
    const Comp = getSyntaxHighlighter();

    const { html, text } = await renderWithLateResolution({
      a: <Comp language="rust" code="fn a() {}" />,
      b: <Comp language={undefined} code="plain b text" />,
      requestStarted: started.promise,
      resolveStale: () => pending.resolve('<pre class="shiki">OLD_A</pre>'),
    });

    expect(text).toContain("plain b text");
    expect(html).not.toContain("OLD_A");
  });
});
