import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { captureTransport } from "../lib/transport";
import type { SessionFilePreview } from "../lib/types";
import { ViewerVisibility } from "../lib/viewerVisibility";
import { MarkdownContent } from "./MarkdownContent";

vi.mock("../lib/transport", async (original) => ({
  ...await original<typeof import("../lib/transport")>(), captureTransport: vi.fn(),
}));

const prefix = "\uFEFF📁 See ";
const link = "[the file](src/example.ts#L2-L3)";
const content = prefix + link + " or `unbound.ts`.";
const event = {
  event_key: "window.v1.generation.event.v1.0",
  file_links: [{ start: prefix.length, end: prefix.length + link.length, file_id: "recorded-id" }],
};

function message(session_key = "session") {
  return <MarkdownContent content={content} file_source={{ session_key, event }} />;
}

const send = vi.fn();
const release = vi.fn();
let disconnect: () => void;
beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(captureTransport).mockReturnValue({
    invoke: send, listen: vi.fn(), release: vi.fn(),
    on_close: handler => { disconnect = handler; return release; },
  });
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("file previews", () => {
  it("uses only matching host spans, sends no path and displays source as text", async () => {
    const source = "  foo\r\n<script>alert(1)</script>\r\n  <div>\r\nend";
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    send.mockResolvedValue({ kind: "text", path: "src/example.ts", text: source, line: 2, end_line: 3 });
    const { container } = render(message());
    const button = screen.getByRole("button", { name: "the file" });
    expect(screen.getAllByRole("button")).toHaveLength(1);
    expect(container.querySelector("[href]")).toBeNull();
    expect(send).not.toHaveBeenCalled();
    button.focus();
    fireEvent.click(button);
    const dialog = screen.getByRole("dialog", { name: "File preview" });
    expect(await within(dialog).findByText("src/example.ts")).toBeVisible();
    expect(send).toHaveBeenCalledExactlyOnceWith("load_session_file", {
      request: { session_key: "session", event_key: event.event_key, file_id: "recorded-id" },
    });
    expect(dialog.querySelector("script")).toBeNull();
    expect(dialog.querySelector("mark")).toHaveTextContent("<script>alert(1)</script> <div>");
    expect(dialog.querySelector("code")?.textContent).toBe(source.replace(/\r\n/g, "\n"));
    fireEvent.click(within(dialog).getByRole("button", { name: "Copy file contents" }));
    expect(await within(dialog).findByRole("status")).toHaveTextContent("Copied");
    expect(writeText).toHaveBeenCalledWith(source);
    fireEvent.click(within(dialog).getByRole("button", { name: "Close file preview" }));
    expect(button).toHaveFocus();
    expect(release).toHaveBeenCalledOnce();
  });

  it("allows retry, handles a missing line and releases a preview on disconnect", async () => {
    send.mockRejectedValueOnce("File unavailable").mockResolvedValue({
      kind: "text", path: "short.rs", text: "one line", line: 12, end_line: 12,
    });
    render(message());
    fireEvent.click(screen.getByRole("button", { name: "the file" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("File unavailable");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("region", { name: "File contents" })).toHaveTextContent("one line");
    expect(screen.getByRole("status")).toHaveTextContent("Line 12 is no longer in this file");
    act(() => disconnect());
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(release).toHaveBeenCalledTimes(2);
  });

  it("discards an outstanding read when switching sessions and closes when the Viewer hides", async () => {
    let finish!: (file: SessionFilePreview) => void;
    send.mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
    const file = { kind: "image", path: "image.png", image: { mime_type: "image/png", data_base64: "eA==" } };
    send.mockResolvedValueOnce(file);
    const view = render(<ViewerVisibility.Provider value>{message()}</ViewerVisibility.Provider>);
    fireEvent.click(screen.getByRole("button", { name: "the file" }));
    expect(screen.getByRole("status")).toHaveTextContent("Loading file");
    view.rerender(<ViewerVisibility.Provider value>{message("new")}</ViewerVisibility.Provider>);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "the file" }));
    const picture = await screen.findByRole("img", { name: "image.png" });
    expect(picture).toHaveAttribute("src", "data:image/png;base64,eA==");
    await act(async () => finish({ kind: "text", text: "old contents", path: "old", line: null, end_line: null }));
    expect(screen.queryByText("old contents")).toBeNull();
    expect(picture).toBeVisible();
    view.rerender(<ViewerVisibility.Provider value={false}>{message("new")}</ViewerVisibility.Provider>);
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
