import { type ReactNode, useCallback, useLayoutEffect, useRef, useState } from "react";
import { errorMessage } from "../lib/state";
import { loadSessionFile } from "../lib/tauri";
import { captureTransport } from "../lib/transport";
import type { LoadSessionFileRequest, SessionFilePreview } from "../lib/types";
import { useViewerVisible } from "../lib/viewerVisibility";
import { CloseIcon, ReadFileIcon } from "./Icons";
import { CopyTextButton } from "./CopyTextButton";
import { MarkdownContent } from "./MarkdownContent";
import { PreviewDialog } from "./PreviewDialog";
import "./FilePreview.css";

type TextFile = Extract<SessionFilePreview, { kind: "text" }>;
type Reading = { status: "loading" } | { status: "error"; message: string } | { status: "ready"; file: SessionFilePreview };

export function FilePreviewLink({ request, children, tool_path }: {
  request: LoadSessionFileRequest; children?: ReactNode; tool_path?: string;
}) {
  const visible = useViewerVisible();
  const [reading, setReading] = useState<Reading | null>(null);
  const release = useRef<() => void>(undefined);
  const close = useCallback(() => {
    release.current?.();
    release.current = undefined;
    setReading(null);
  }, []);
  useLayoutEffect(() => {
    if (!visible) close();
    return () => release.current?.();
  }, [visible, close]);

  function open() {
    release.current?.();
    // Pin the selected machine for this click. Late replies cannot reopen a
    // dismissed dialog or appear in a new session after navigation.
    const transport = captureTransport();
    let active = true;
    const unlisten = transport.on_close(close);
    release.current = () => { active = false; unlisten(); };
    setReading({ status: "loading" });
    void loadSessionFile(request, transport.invoke).then(
      file => { if (active) setReading({ status: "ready", file }); },
      failure => { if (active) setReading({ status: "error", message: errorMessage(failure) }); },
    );
  }

  return <>
    <button type="button" className={tool_path ? "technical-event__inspect" : "markdown-content__link file-reference"}
      aria-label={tool_path ? `Preview ${tool_path}` : undefined} title="Preview file"
      aria-haspopup="dialog" onClick={open}>
      {tool_path ? <ReadFileIcon /> : <ReadFileIcon width="1em" height="1em" />}{children}
    </button>
    {visible && reading && <FilePreview reading={reading} on_close={close} retry={open} />}
  </>;
}

function FilePreview({ reading, on_close, retry }: { reading: Reading; on_close: () => void; retry: () => void }) {
  const file = reading.status === "ready" ? reading.file : null;
  const markdown = file?.kind === "text" && /\.(md|markdown)$/i.test(file.path) && file.text.length <= 64 * 1024;
  const [formatted, setFormatted] = useState<boolean | null>(null);
  const preview = markdown && (formatted ?? !file.line);
  return <PreviewDialog class_name="file-preview" label="File preview" on_close={on_close}>
    <header className="file-preview__header">
      <ReadFileIcon />
      <span className="file-preview__path" dir="auto">{file?.path ?? "File preview"}</span>
      <button type="button" className="file-preview__close" aria-label="Close file preview" onClick={on_close}><CloseIcon /></button>
    </header>
    {reading.status === "loading" && <div className="file-preview__notice" role="status">Loading file…</div>}
    {reading.status === "error" && <div className="file-preview__notice" role="alert">
      <strong>File unavailable</strong>
      <span>{reading.message}</span>
      <button type="button" className="text-button" onClick={retry}>Try again</button>
    </div>}
    {file?.kind === "image" && <div className="file-preview__image">
      <img src={`data:${file.image.mime_type};base64,${file.image.data_base64}`} alt={file.path} />
    </div>}
    {file?.kind === "text" && <>
      <div className="file-preview__toolbar">
        {markdown ? <div className="file-preview__modes" role="group" aria-label="Markdown view">
          <button type="button" aria-pressed={preview} onClick={() => setFormatted(true)}>Preview</button>
          <button type="button" aria-pressed={!preview} onClick={() => setFormatted(false)}>Source</button>
        </div> : <span>{!file.line ? "Source" : file.end_line && file.end_line > file.line
          ? `Lines ${file.line}–${file.end_line}` : `Line ${file.line}`}</span>}
        <CopyTextButton text={file.text} label="Copy file contents" class_name="file-preview__copy" show_label />
      </div>
      {!file.text ? <div className="file-preview__notice">This file is empty.</div>
        : preview ? <div className="file-preview__markdown" tabIndex={0}><MarkdownContent content={file.text} literal_html /></div>
        : <FileSource file={file} />}
    </>}
  </PreviewDialog>;
}

function FileSource({ file }: { file: TextFile }) {
  const viewport = useRef<HTMLDivElement>(null);
  const focus = useRef<HTMLElement>(null);
  // Keep each terminator with its line, including blank lines on either
  // side of the mark. Selection across the highlight preserves line breaks.
  const text = file.text.replace(/\r\n?/g, "\n");
  const lines = text.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  const first = file.line && file.line <= lines.length ? file.line - 1 : null;
  const end = Math.min(file.end_line ?? file.line ?? 0, lines.length);
  useLayoutEffect(() => {
    // Center vertically only. Bringing the full mark into view horizontally
    // would slide the first columns behind the sticky line numbers on phones.
    const container = viewport.current;
    const target = focus.current;
    if (!container || !target) return;
    const top = target.getBoundingClientRect().top - container.getBoundingClientRect().top;
    container.scrollTop += top - Math.max(0, (container.clientHeight - target.offsetHeight) / 2);
  }, [file]);
  // Keep a bounded number of DOM nodes even for files with many short lines.
  return <>
    {file.line && first === null && <div className="file-preview__missing" role="status">Line {file.line} is no longer in this file.</div>}
    <div className="file-source" tabIndex={0} role="region" aria-label="File contents" ref={viewport}>
      <pre aria-hidden="true">{lines.map((_, i) => i + 1).join("\n")}</pre>
      <pre><code>{first === null ? text : <>
        {lines.slice(0, first).join("")}
        <mark ref={focus}>{lines.slice(first, end).join("")}</mark>
        {lines.slice(end).join("")}
      </>}</code></pre>
    </div>
  </>;
}
