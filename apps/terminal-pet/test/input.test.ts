import { describe, expect, test } from "bun:test";
import { TerminalInputEditor } from "../src/input";

import { inputTarget, sessionInputAdmissionStatus } from "../src/session_input";
import { PetStore } from "../src/state";
import { petEvent } from "./fixtures";

const encoder = new TextEncoder();

describe("TerminalInputEditor", () => {
  test("collects text, edits it, and submits on Enter", () => {
    const editor = new TerminalInputEditor();

    expect(editor.begin()).toBe(true);
    expect(editor.feed(encoder.encode("hello"))).toEqual([
      { type: "changed" }
    ]);
    expect(editor.feed(Uint8Array.of(0x7f))).toEqual([
      { type: "changed" }
    ]);
    expect(editor.value).toBe("hell");
    expect(editor.feed(encoder.encode("o\r"))).toEqual([
      { type: "changed" },
      { type: "submitted", text: "hello" }
    ]);
    expect(editor.active).toBe(false);
  });

  test("cancels on Escape without submitting the draft", () => {
    const editor = new TerminalInputEditor();

    editor.begin();
    editor.feed(encoder.encode("draft"));
    expect(editor.feed(Uint8Array.of(0x1b))).toEqual([
      { type: "cancelled" }
    ]);
    expect(editor.value).toBe("");
    expect(editor.active).toBe(false);
  });

  test("keeps UTF-8 input intact across chunks", () => {
    const editor = new TerminalInputEditor();
    editor.begin();

    const bytes = encoder.encode("你好");
    expect(editor.feed(bytes.slice(0, 2))).toEqual([]);
    expect(editor.feed(bytes.slice(2))).toEqual([
      { type: "changed" }
    ]);
    expect(editor.value).toBe("你好");
  });
});

describe("daemon input", () => {
  test("editing pins an exact observed key even when a second source has the same native ID", () => {
    const store = new PetStore();
    const running = petEvent({ type: "session_state", is_running: true, requires_input: false });
    store.ingest(running, 10);
    const first = store.snapshot(11).focus!;
    const draft = inputTarget(first);
    expect(draft).toBe(running.session_key);
    expect(inputTarget({ ...first, is_provisional: true })).toBeUndefined();
    store.ingest({ ...running, session_key: "another-root", event: { ...running.event, requires_input: true } }, 20);
    expect(inputTarget(store.snapshot(21).focus)).toBe("another-root");
    expect(draft).toBe(running.session_key);
    expect(store.snapshot(21).sessions).toHaveLength(2);
    store.ingest({ ...running, session_key: "another-root" }, 30);
    expect(store.snapshot(31).state).toBe("running");
    expect(store.snapshot(31).total_sessions).toBe(2);
  });

  test("committed activity clears stale questions and tool leases", () => {
    const store = new PetStore();
    store.ingest(petEvent({ type: "question_request", request_id: "one", is_blocking: true }), 1);
    expect(store.snapshot(2).state).toBe("needs_input");
    store.ingest(petEvent({ type: "session_state", is_running: false, requires_input: false }), 3);
    expect(store.snapshot(4).state).toBe("idle");
  });

  test("distinguishes an unknown admission from a rejected send", () => {
    const label = (status: "unknown" | "not_sent") =>
      sessionInputAdmissionStatus({ request_id: "id", status, message: "reason" });
    expect(label("unknown")).toBe("Delivery unknown · reason");
    expect(label("not_sent")).toBe("Not sent · reason");
  });
});
