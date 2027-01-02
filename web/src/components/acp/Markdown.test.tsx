// @vitest-environment jsdom
// The assistant-ui primitive needs a message context, so it is mocked; the wrapper's
// captured override components are tested directly.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import ReactMarkdown from "react-markdown";

import type { FileRefSession } from "../../lib/fileRef";

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "vitesse-dark", appearance: "dark" }),
}));

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue("<pre><code>highlighted</code></pre>"),
}));

interface PrimitiveCall {
  text: string;
  smooth: boolean;
  remarkPlugins: NonNullable<MarkdownTextPrimitiveProps["remarkPlugins"]>;
  components: Omit<NonNullable<MarkdownTextPrimitiveProps["components"]>, "SyntaxHighlighter"> & {
    SyntaxHighlighter?: React.ComponentType<ShikiCodeProps>;
  };
}

const primitiveCalls: PrimitiveCall[] = [];

vi.mock("@assistant-ui/react-markdown", () => ({
  MarkdownTextPrimitive: (props: {
    preprocess: () => string;
    smooth?: boolean;
    remarkPlugins?: MarkdownTextPrimitiveProps["remarkPlugins"];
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
    const { a, img, table, blockquote } = props.components ?? {};
    return (
      <div data-testid="markdown-primitive" className={props.className}>
        <ReactMarkdown remarkPlugins={props.remarkPlugins} components={{ a, img, table, blockquote }}>
          {text}
        </ReactMarkdown>
      </div>
    );
  },
}));

vi.mock("../../lib/clipboard", () => ({
  writeClipboard: vi.fn().mockResolvedValue(true),
}));

import { Markdown, type ShikiCodeProps } from "./Markdown";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { highlightSnippet } from "../../lib/snippetHighlighter";
import { writeClipboard } from "../../lib/clipboard";
import type { MarkdownTextPrimitiveProps } from "@assistant-ui/react-markdown";
import { renderWithLateResolution } from "../../__tests__/lateResolution";

beforeEach(() => {
  primitiveCalls.length = 0;
});

afterEach(() => {
  cleanup();
});

/** The override the wrapper registers under `key`. */
function override<K extends keyof PrimitiveCall["components"]>(key: K): NonNullable<PrimitiveCall["components"][K]> {
  render(<Markdown text="x" />);
  const component = primitiveCalls.at(-1)?.components[key];
  if (!component) throw new Error(`Missing markdown override: ${key}`);
  return component;
}

const codeComponents: ShikiCodeProps["components"] = {
  Pre: ({ node: _node, ...props }) => <pre {...props} />,
  Code: ({ node: _node, ...props }) => <code {...props} />,
};

function renderIn(node: React.ReactNode, ctx: Parameters<typeof AcpFileRefContext.Provider>[0]["value"] = {}) {
  return render(<AcpFileRefContext.Provider value={ctx}>{node}</AcpFileRefContext.Provider>);
}

function click(el: Element) {
  const event = new MouseEvent("click", { bubbles: true, cancelable: true });
  fireEvent(el, event);
  return event;
}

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
    const Anchor = override("a");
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
    const Anchor = override("a");
    const onOpenFileRef = vi.fn();
    const { container } = renderIn(<Anchor href={IN_REPO}>app.ts</Anchor>, { onOpenFileRef, fileRefSession });
    expect(click(container.querySelector("a")!).defaultPrevented).toBe(true);
    expect(onOpenFileRef).toHaveBeenCalledWith({ path: "/Users/me/repo/src/app.ts", line: 42 });
  });

  it.each([
    ["/aoe/artifacts/shot.png", "/api/sessions/sess-1/artifacts/shot.png"],
    ["/home/u/.aoe/artifacts/sess-1/sub/x.png", "/api/sessions/sess-1/artifacts/sub/x.png"],
  ])("maps artifact path %s to the authenticated route", (href, route) => {
    const Anchor = override("a");
    const { container } = renderIn(<Anchor href={href}>x</Anchor>, {
      onOpenFileRef: vi.fn(),
      fileRefSession: artSession,
    });
    expect(container.querySelector("a.acp-artifact-link")?.getAttribute("href")).toBe(route);
  });

  it("img never emits a raw local path as src, and leaves external images alone", () => {
    const Img = override("img");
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

describe("code block header", () => {
  it.each([
    ["rust", "rust"],
    [undefined, "text"],
  ])("labels language %s and copies the raw source", (language, label) => {
    const Highlighter = override("SyntaxHighlighter");
    const { container, getByText } = render(
      <Highlighter components={codeComponents} language={language} code="alert('hi')" />,
    );
    expect(container.textContent).toContain(label);
    fireEvent.click(getByText("copy"));
    expect(writeClipboard).toHaveBeenCalledWith("alert('hi')");
  });
});

describe("ShikiSyntaxHighlighter stale-content transitions (#3974)", () => {
  afterEach(() => {
    vi.mocked(highlightSnippet).mockReset();
    vi.mocked(highlightSnippet).mockResolvedValue("<pre><code>highlighted</code></pre>");
  });

  it("ignores a late resolution from a superseded request (pending A → committed B → late A)", async () => {
    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });
    const Comp = override("SyntaxHighlighter");

    const { html, text } = await renderWithLateResolution({
      a: <Comp components={codeComponents} language="rust" code="fn a() {}" />,
      b: <Comp components={codeComponents} language={undefined} code="plain b text" />,
      requestStarted: started.promise,
      resolveStale: () => pending.resolve('<pre class="shiki">OLD_A</pre>'),
    });

    expect(text).toContain("plain b text");
    expect(html).not.toContain("OLD_A");
  });
});
