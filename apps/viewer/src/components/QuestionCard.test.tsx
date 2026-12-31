import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { EventDetail, TimelineItem } from "../lib/types";
import { EventCard } from "./EventCard";
import { QuestionAnswersProvider } from "./QuestionAnswersProvider";
import type { CommandInvoker } from "../lib/transport";

afterEach(cleanup);

const event: TimelineItem = {
  event_key: "event.v1.question", type: "question_request", provider: "codex",
  timestamp: null, phase: "finished", role: null, title: "Questions",
  summary: "Choose storage", summary_truncated: false,
  is_hidden: false, is_error: null, tool: null, usage: null, reasoning: null,
};

function detail(overrides: Partial<EventDetail> = {}): EventDetail {
  return {
    event_key: event.event_key, native: null, tool_output: null, is_hidden: false,
    event: {
      type: "question_request", is_blocking: false,
      text: "Fallback text should not duplicate the structured questions",
      questions: [
        { header: "Storage", question: "Choose **storage**", options: [
          { label: "SQLite (Recommended)", description: "Keep it local" },
          { label: "Postgres", description: null },
        ], allows_free_text: true, is_secret: false },
        { header: null, question: "Any constraints?", options: null, allows_free_text: true, is_secret: true },
      ],
    },
    ...overrides,
  };
}

function card(props: Partial<React.ComponentProps<typeof EventCard>> = {}) {
  return <EventCard event={event} button_id="question-button" is_selected={false}
    is_expanded={true} detail={detail()} detail_error={null} detail_loading={false}
    on_toggle={vi.fn()} on_select={vi.fn()} on_retry_detail={vi.fn()} {...props} />;
}

describe("historical question cards", () => {
  it("asks the selected host to verify pending blocking questions before offering answers", async () => {
    const send = vi.fn(async () => ({ available: true, target: { runtime_id: "agent", instance_id: "one", interaction_id: "live" }, message: "", question_ids: ["q1"], max_length: 1000 }));
    const native = detail({ event: { type: "question_request", request_id: "callback", is_blocking: true,
      questions: [{ id: "q1", header: "Choice", question: "Continue?", options: [{ label: "Yes" }], allows_free_text: true }] } });
    render(<QuestionAnswersProvider send={send as CommandInvoker}>{card({ session_key: "session", question_is_pending: true, detail: native })}</QuestionAnswersProvider>);
    expect(await screen.findByRole("radio", { name: "Yes" })).toBeVisible();
    expect(send).toHaveBeenCalledWith("get_session_question_status", { request: { session_key: "session", question_request_id: "callback" } });
    expect(screen.queryByText("Answer this question in Codex Desktop.")).not.toBeInTheDocument();
  });
  it("renders recorded replies as user input without requiring expansion or details", () => {
    const reply = { ...event, type: "question_reply", title: "Question answers", summary: "Which **storage engine**?\n\n> SQLite\n> \n> Keep it **local**.", role: "user" };
    const on_toggle = vi.fn();
    const view = render(card({ event: reply, is_expanded: false, detail: null, on_toggle }));
    expect(screen.getByText("SQLite", { selector: "p" })).toBeInTheDocument();
    expect(screen.getByText("local").tagName).toBe("STRONG");
    expect(screen.getByText("storage engine")).toBeInTheDocument();
    expect(screen.getByText("SQLite", { selector: "p" }).closest("blockquote")).toBeInTheDocument();
    expect(view.container.querySelector('[data-presentation="bubble"][data-role="user"]')).toBeInTheDocument();
    expect(screen.queryByRole("button", { expanded: false })).not.toBeInTheDocument();
    expect(on_toggle).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Inspect user message" })).toBeInTheDocument();
  });

  it("shows an empty recorded reply as a user frame", () => {
    render(card({ event: { ...event, type: "question_reply", role: "user", summary: "No answers recorded" }, detail: null, is_expanded: false }));
    expect(screen.getByText("No answers recorded")).toBeInTheDocument();
  });

  it("marks only correlated recorded selections and updates them after a reply arrives", () => {
    const recorded = detail();
    (recorded.event as { questions: { id?: string }[] }).questions[0].id = "storage";
    const view = render(card({ detail: recorded }));
    expect(screen.queryByText("✓ Selected")).not.toBeInTheDocument();
    view.rerender(card({ detail: recorded, event: { ...event,
      question_selections: [{ question_id: "storage", option_indices: [0] }, { question_id: "other", option_indices: [1] }],
    } }));
    expect(screen.getByText("✓ Selected")).toBeInTheDocument();
    expect(screen.getByText("SQLite", { selector: "strong" }).closest("li")).toHaveAttribute("data-selected", "true");
    expect(screen.getByText("Postgres", { selector: "strong" }).closest("li")).toHaveAttribute("data-selected", "false");
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();
  });

  it("shows custom recorded answers beside options and for free-text-only questions", () => {
    const recorded = detail();
    const rows = (recorded.event as { questions: { id?: string }[] }).questions;
    rows[0].id = "storage"; rows[1].id = "constraints";
    render(card({ detail: recorded, event: { ...event, question_selections: [
      { question_id: "storage", option_indices: [0], written_answer: "Keep it **local**." },
      { question_id: "constraints", option_indices: [], written_answer: "Works offline." },
    ] } }));
    expect(screen.getAllByText("✓ Recorded answer")).toHaveLength(2);
    expect(screen.getByText("local")).toBeInTheDocument();
    expect(screen.getByText("Works offline.")).toBeInTheDocument();
    expect(screen.getByText("✓ Selected")).toBeInTheDocument();
  });

  it("shows questions and choices as recorded content without answer controls or completion status", () => {
    render(card());
    expect(screen.getByText("Recorded asynchronous question request")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Storage" })).toBeInTheDocument();
    expect(screen.getByText("storage").tagName).toBe("STRONG");
    expect(screen.getAllByRole("listitem")).toHaveLength(2);
    expect(screen.getByText("Recommended")).toBeInTheDocument();
    expect(screen.getByText("1 of 2")).toBeInTheDocument();
    expect(screen.getByText("2 of 2")).toBeInTheDocument();
    expect(screen.getByRole("list", { name: "Recorded options" }).tagName).toBe("OL");
    expect(screen.getByText("SQLite", { selector: "strong" })).toBeInTheDocument();
    expect(screen.getByText(/Keep it local/)).toBeInTheDocument();
    expect(screen.getByText("Any constraints?")).toBeInTheDocument();
    expect(screen.getByText("Secret answer requested")).toBeInTheDocument();
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(screen.queryByText("finished")).not.toBeInTheDocument();
    expect(screen.queryByText(/Fallback text/)).not.toBeInTheDocument();
  });

  it("uses shared expansion and ignores detail from another event", () => {
    const on_toggle = vi.fn();
    const { rerender } = render(card({ is_expanded: false, on_toggle }));
    fireEvent.click(screen.getByRole("button", { name: "Questions: Choose storage" }));
    expect(on_toggle).toHaveBeenCalledWith(event.event_key);
    rerender(card({ detail: detail({ event_key: "event.v1.other" }), detail_loading: true }));
    expect(screen.getByRole("status")).toHaveTextContent("Loading questions");
    expect(screen.queryByText("SQLite", { selector: "strong" })).not.toBeInTheDocument();
  });

  it("shows retry, refresh errors, and detail truncation", () => {
    const on_retry_detail = vi.fn();
    const { rerender } = render(card({ detail: null, detail_error: "Snapshot changed", on_retry_detail }));
    expect(screen.getByRole("alert")).toHaveTextContent("Snapshot changed");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(on_retry_detail).toHaveBeenCalledOnce();
    rerender(card({ detail_error: "Refresh failed" }));
    expect(screen.getByText("SQLite", { selector: "strong" })).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("Refresh failed");
    rerender(card({ detail: detail({ event: { truncated: true } }) }));
    expect(screen.getByRole("status")).toHaveTextContent("detail size limit");
  });

  it("honors hidden content", () => {
    render(card({ detail: detail({ is_hidden: true }) }));
    expect(screen.getByText("Questions are hidden by the provider.")).toBeInTheDocument();
    expect(screen.queryByText("SQLite", { selector: "strong" })).not.toBeInTheDocument();
  });

  it("does not invent a blocking mode when only a historical tool invocation was recorded", () => {
    render(card({ detail: detail({ event: {
      type: "question_request", is_blocking: null, questions: [{ question: "Choose storage", options: null }],
    } }) }));
    expect(screen.queryByText("Recorded blocking question request")).not.toBeInTheDocument();
    expect(screen.queryByText("Recorded asynchronous question request")).not.toBeInTheDocument();
    expect(screen.getByText("Choose storage", { selector: "p" })).toBeInTheDocument();
  });
});
