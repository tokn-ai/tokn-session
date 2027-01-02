import { createContext, type ReactNode, useContext, useMemo } from "react";
import { FilePreviewLink } from "./FilePreview";
import { WebLink, safeWebUrl } from "./WebLink";
import { InlineMessageImage } from "./MessageImages";
import { CopyTextButton } from "./CopyTextButton";
import { markdownRangeKey } from "../lib/markdownImages";
import type { MessageImageSummary, TimelineItem } from "../lib/types";
import ReactMarkdown, { type Components, type ExtraProps, type UrlTransform } from "react-markdown";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";

export interface MarkdownImageContext {
  session_key: string;
  event_key: string;
  revision: string | null;
  bindings: ReadonlyMap<string, MessageImageSummary>;
}
interface MarkdownRenderContext {
  images?: MarkdownImageContext;
  files?: { session_key: string; event_key: string; bindings: ReadonlyMap<string, string> };
  boundary: { end: number; ends_with_fence: boolean; prefix: string } | null;
}
const MarkdownContext = createContext<MarkdownRenderContext>({ boundary: null });

interface MarkdownContentProps {
  content: string;
  class_name?: string;
  image_context?: MarkdownImageContext;
  file_source?: { session_key: string; event: Pick<TimelineItem, "event_key" | "file_links"> };
  literal_html?: boolean;
  partial?: boolean;
}

const ALLOWED_ELEMENTS = [
  "a",
  "blockquote",
  "br",
  "code",
  "del",
  "em",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "hr",
  "img",
  "input",
  "li",
  "ol",
  "p",
  "pre",
  "strong",
  "table",
  "tbody",
  "td",
  "th",
  "thead",
  "tr",
  "ul",
] as const;

const safeUrlTransform: UrlTransform = (url, key) => key === "href" ? safeWebUrl(url) : "";

function containsImage(node: ExtraProps["node"]): boolean {
  return !!node && (node.tagName === "img" || node.children.some(child => child.type === "element" && containsImage(child)));
}

function FileReference({ node, children, fallback = children }: ExtraProps & { children: ReactNode; fallback?: ReactNode }) {
  const { files } = useContext(MarkdownContext);
  const key = markdownRangeKey(node?.position?.start.offset, node?.position?.end.offset);
  const file_id = key && files?.bindings.get(key);
  if (!files || !file_id) return fallback;
  const { session_key, event_key } = files;
  return <FilePreviewLink key={JSON.stringify([session_key, event_key, file_id])} request={{ session_key, event_key, file_id }}>
    {children}
  </FilePreviewLink>;
}

const MARKDOWN_COMPONENTS = {
  pre({ node, children }) {
    const { boundary } = useContext(MarkdownContext);
    const code = node?.children[0];
    if (code?.type !== "element" || code.tagName !== "code" || code.children[0]?.type !== "text") {
      return <pre>{children}</pre>;
    }
    const classes = code.properties.className;
    const language = Array.isArray(classes) && classes.find(name => typeof name === "string" && name.startsWith("language-"));
    const text = code.children[0].value.replace(/\n$/, "");
    const position = node?.position;
    const touchesBoundary = boundary && (position?.end.offset ?? Infinity) >= boundary.end;
    // A parsed closing fence occupies a source line that is absent from the code
    // body. This also distinguishes fence-like code inside lists and blockquotes.
    const closedAtBoundary = touchesBoundary && boundary.ends_with_fence && position && position.end.column > 1
      && position.end.line - position.start.line > (text ? text.split(/\r\n|[\r\n]/).length : 0);
    return <figure className="markdown-code">
      <figcaption>
        <span>{typeof language === "string" ? language.slice("language-".length) : "Code"}</span>
        {(!touchesBoundary || closedAtBoundary) && <span className="markdown-code__actions">
          <CopyTextButton text={text} label="Copy code" class_name="markdown-code__copy" show_label />
        </span>}
      </figcaption>
      <pre>{children}</pre>
    </figure>;
  },
  a({ href, node, children }) {
    const { boundary } = useContext(MarkdownContext);
    // GFM can parse a bare URL before the host has finished sending it.
    // Delimited Markdown links and URLs followed by whitespace are complete.
    const start = node?.position?.start.offset;
    if (href && boundary && start != null && (node?.position?.end.offset ?? 0) >= boundary.prefix.length
      && /^(https?:\/\/|www\.)/i.test(boundary.prefix.slice(start))) return children;
    // An authorized inline image has its own button. Keep both actions reachable
    // without nesting interactive elements or navigating when the image opens.
    const linkedImage = containsImage(node);
    const label = linkedImage ? "Open link" : children || href;
    const link = href
      ? <WebLink class_name="markdown-content__link" url={href}>{label}</WebLink>
      : <FileReference node={node} fallback={linkedImage ? null : children}>{linkedImage ? "Preview file" : children}</FileReference>;
    return linkedImage ? <>{children} {link}</> : link;
  },
  code({ node, children, className }) {
    return <code className={className}><FileReference node={node}>{children}</FileReference></code>;
  },
  img({ alt, node }) {
    const { images: context } = useContext(MarkdownContext);
    const key = markdownRangeKey(node?.position?.start.offset, node?.position?.end.offset);
    const image = key ? context?.bindings.get(key) : null;
    if (context && image) return <InlineMessageImage session_key={context.session_key} event_key={context.event_key}
      revision={context.revision} image={image} alt_text={alt} />;
    const label = alt ? `Image: ${alt}` : "Image";
    return (
      <span aria-label={label} className="markdown-content__image" role="img">
        {alt ? `[Image: ${alt}]` : "[Image]"}
      </span>
    );
  },
  input({ checked }) {
    return (
      <input
        aria-label={checked ? "Completed task" : "Incomplete task"}
        checked={checked ?? false}
        disabled
        readOnly
        type="checkbox"
      />
    );
  },
  table({ children }) {
    return (
      <div className="markdown-content__table-wrap">
        <table>{children}</table>
      </div>
    );
  },
} satisfies Components;

export function MarkdownContent({ content, class_name, image_context, file_source, literal_html = false, partial = false }: MarkdownContentProps) {
  const rootClassName = ["markdown-content", class_name].filter(Boolean).join(" ");
  // remark counts positions after a leading BOM. The preview's ellipsis is not
  // evidence that the preceding block finished in the original message.
  const prefix = partial ? content.replace(/^\uFEFF/, "").replace(/…$/, "") : null;
  const boundary = prefix === null ? null : {
    prefix, end: prefix.trimEnd().length, ends_with_fence: /(?:`{3,}|~{3,})$/.test(prefix.trimEnd()),
  };
  const files = useMemo(() => {
    if (!file_source?.event.file_links?.length) return;
    const { session_key, event } = file_source;
    const bindings = new Map<string, string>();
    const offset = content.startsWith("\uFEFF") ? 1 : 0;
    for (const { start, end, file_id } of event.file_links ?? []) {
      const key = markdownRangeKey(start - offset, end - offset);
      if (key && end <= content.length) bindings.set(key, file_id);
    }
    return { session_key, event_key: event.event_key, bindings };
  }, [file_source, content]);

  return (
    <div className={rootClassName}>
      <MarkdownContext.Provider value={{ images: image_context, files, boundary }}>
        <ReactMarkdown
          allowedElements={ALLOWED_ELEMENTS}
          components={MARKDOWN_COMPONENTS}
          remarkPlugins={[remarkGfm, remarkBreaks]}
          skipHtml={!literal_html}
          urlTransform={safeUrlTransform}
        >
          {content}
        </ReactMarkdown>
      </MarkdownContext.Provider>
    </div>
  );
}
