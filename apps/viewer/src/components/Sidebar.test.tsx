import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useState, type ComponentProps } from "react";
import { PROVIDERS, type RegisteredProject, type SessionOrder, type SessionSummary, type ViewerProvider } from "../lib/types";
import type { SessionDraft } from "../lib/useSessionDrafts";
import { Sidebar } from "./Sidebar";

afterEach(cleanup);

function session(overrides: Partial<SessionSummary> = {}): SessionSummary {
  return {
    session_key: "codex:session",
    session_id: "01991dce-7f6a-7000-8000-000000000001",
    parent_session_id: null,
    is_subagent: false,
    provider: "codex",
    title: null,
    preview: null,
    project: "Viewer",
    cwd: "/work/viewer",
    updated_at_ms: null,
    timestamp: null,
    agent_path: null,
    agent_nickname: null,
    agent_role: null,
    child_count: 0,
    message_count: null,
    event_count: null,
    history_status: null,
    has_unread: false,
    ...overrides,
  };
}

function renderSidebar(
  sessions: SessionSummary[],
  pendingProviders: ViewerProvider[] = [],
  error: string | null = null,
  onCollapse?: () => void,
  order: SessionOrder = "time",
  extra: Partial<ComponentProps<typeof Sidebar>> = {},
) {
  return render(
    <Sidebar
      order={order}
      enabled_providers={new Set(["codex"])}
      error={error}
      has_more={false}
      is_loading={false}
      is_loading_more={false}
      on_children_load={vi.fn()}
      on_collapse={onCollapse}
      on_children_load_more={vi.fn()}
      on_children_retry={vi.fn()}
      on_load_more={vi.fn()}
      on_provider_toggle={vi.fn()}
      on_retry={vi.fn()}
      on_search_change={vi.fn()}
      on_session_select={vi.fn()}
      search=""
      session_children={new Map()}
      selected_session_key={null}
      sessions={sessions}
      source_errors={[]}
      pending_providers={pendingProviders}
      {...extra}
    />,
  );
}

describe("draft project membership", () => {
  const projects: RegisteredProject[] = [
    { project_id: "alpha", name: "Alpha", group_key: "/alpha", folder_path: "/alpha", created_at_ms: 2, available: true },
    { project_id: "beta", name: "Beta", group_key: "/beta", folder_path: "/beta", created_at_ms: 1, available: true },
  ];
  function draft(project_id: string, overrides: Partial<SessionDraft> = {}): SessionDraft {
    return { draft_id: "draft", project_id, prompt: "Planned task", selection: { provider: "codex" }, model: null, images: [],
      snapshot: null, sending: false, uncertain: false, locked: false, can_discard: true, error: null, image_error: null, ...overrides };
  }
  function ProjectSidebar(props: Partial<ComponentProps<typeof Sidebar>>) {
    return <Sidebar order="project" registered_projects={projects} workspace_available on_draft_select={vi.fn()}
      sessions={[]} session_children={new Map()} selected_session_key={null} enabled_providers={new Set(["codex"])}
      search="" is_loading={false} error={null} source_errors={[]} pending_providers={[]} has_more={false} is_loading_more={false}
      on_search_change={vi.fn()} on_provider_toggle={vi.fn()} on_session_select={vi.fn()}
      on_children_load={vi.fn()} on_children_retry={vi.fn()} on_children_load_more={vi.fn()} on_retry={vi.fn()} on_load_more={vi.fn()}
      {...props} />;
  }
  const group = (name: string) => screen.getByRole("heading", { name: new RegExp(`^${name}`) }).closest("section")!;

  it("places a draft inside its target project and keeps draft selection separate from native history", () => {
    const select_draft = vi.fn(); const select_native = vi.fn();
    render(<ProjectSidebar drafts={[draft("beta")]} on_draft_select={select_draft} on_session_select={select_native} />);
    const row = within(group("Beta")).getByRole("button", { name: "Planned task, Codex draft in Beta" });
    expect(within(group("Alpha")).queryByRole("button", { name: /Codex draft/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: /^Drafts/ })).not.toBeInTheDocument();
    expect(within(group("Beta")).queryByText("No sessions yet")).not.toBeInTheDocument();
    expect(within(group("Alpha")).getByText("No sessions yet")).toBeInTheDocument();
    expect(within(row).queryByText("Beta")).not.toBeInTheDocument();
    fireEvent.click(row);
    expect(select_draft).toHaveBeenCalledExactlyOnceWith("draft");
    expect(select_native).not.toHaveBeenCalled();
  });

  it("moves the same draft when its target project changes", () => {
    const view = render(<ProjectSidebar drafts={[draft("alpha")]} selected_draft_id="draft" />);
    expect(within(group("Alpha")).getByRole("button", { name: /Codex draft/ })).toHaveAttribute("aria-current", "page");
    view.rerender(<ProjectSidebar drafts={[draft("beta")]} selected_draft_id="draft" />);
    expect(within(group("Alpha")).queryByRole("button", { name: /Codex draft/ })).not.toBeInTheDocument();
    expect(within(group("Beta")).getByRole("button", { name: /Codex draft/ })).toHaveAttribute("aria-current", "page");
    expect(screen.getAllByRole("button", { name: /Codex draft/ })).toHaveLength(1);
  });

  it("keeps the target group visible for matching draft text and for the selected draft", () => {
    const view = render(<ProjectSidebar drafts={[draft("beta", { prompt: "Investigate cache" })]} search="cache" />);
    expect(within(group("Beta")).getByRole("button", { name: /Investigate cache/ })).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: /^Alpha/ })).not.toBeInTheDocument();
    view.rerender(<ProjectSidebar drafts={[draft("beta")]} selected_draft_id="draft" search="unrelated text" />);
    expect(within(group("Beta")).getByRole("button", { name: /Planned task/ })).toHaveAttribute("aria-current", "page");
  });

  it("renders exact folder drafts once when their registrations share a repository group", () => {
    const folders = [projects[0], { ...projects[1], group_key: "/alpha", folder_path: "/worktrees/alpha" }];
    render(<ProjectSidebar registered_projects={folders}
      drafts={[draft("alpha", { draft_id: "main", prompt: "Main work" }), draft("beta", { draft_id: "worktree", prompt: "Worktree work" })]} />);
    const repository = group("Alpha");
    expect(within(repository).getByRole("button", { name: "Main work, Codex draft in Alpha" })).toBeInTheDocument();
    expect(within(repository).getByRole("button", { name: "Worktree work, Codex draft in Beta" })).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: /Codex draft/ })).toHaveLength(2);
    expect(screen.queryByRole("heading", { name: /^Beta/ })).not.toBeInTheDocument();
  });

  it("keeps unassigned and missing-registration drafts accessible without assigning another project", () => {
    render(<ProjectSidebar drafts={[draft("", { draft_id: "unassigned", prompt: "Choose later" }), draft("removed", { draft_id: "missing", prompt: "Missing folder" })]} />);
    expect(screen.getByRole("button", { name: "Choose later, Codex draft" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Missing folder, Codex draft" })).toBeInTheDocument();
    expect(within(group("Alpha")).queryByRole("button", { name: /Codex draft/ })).not.toBeInTheDocument();
    expect(within(group("Beta")).queryByRole("button", { name: /Codex draft/ })).not.toBeInTheDocument();
  });

  it("keeps target project information on time-view draft rows", () => {
    render(<ProjectSidebar order="time" drafts={[draft("beta")]} />);
    const row = screen.getByRole("button", { name: "Planned task, Codex draft in Beta" });
    expect(within(row).getByText("Beta")).toHaveClass("session-row__project");
    expect(screen.getByRole("heading", { name: /^Drafts/ })).toBeInTheDocument();
  });
});

describe("Sidebar session identity", () => {
  it("offers provider-neutral desktop creation independently of provider filters", () => {
    const start = vi.fn();
    const extra = { workspace_available: true, on_new_session: start, registered_projects: [
      { project_id: "saved", group_key: "/repo", folder_path: "/repo", name: "Saved repo", created_at_ms: 1, available: true },
    ] };
    renderSidebar([], [], null, undefined, "time", extra);
    fireEvent.click(screen.getByRole("button", { name: "New session" }));
    expect(start).toHaveBeenCalledExactlyOnceWith();
    cleanup();
    renderSidebar([], [], null, undefined, "time", { ...extra, workspace_available: false });
    expect(screen.getByRole("button", { name: "New session" })).toBeDisabled();
  });
  it("keeps an empty registered project visible and starts from its repository group", () => {
    const start = vi.fn();
    renderSidebar([], [], null, undefined, "project", { workspace_available: true, on_new_session: start,
      registered_projects: [{ project_id: "saved", group_key: "/repo", folder_path: "/trees/task/repo", name: "Saved repo", created_at_ms: 1, available: true }] });
    expect(screen.getByText("No sessions yet")).toBeInTheDocument();
    expect(screen.queryByText("No sessions found")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "New session in Saved repo" }));
    expect(start).toHaveBeenCalledExactlyOnceWith("/repo");
    expect(screen.queryByRole("button", { name: /, Pi session / })).not.toBeInTheDocument();
  });
  it("keeps New session accessible before any folders have been discovered or registered", () => {
    const start = vi.fn();
    renderSidebar([], [], null, undefined, "project", { workspace_available: true, on_new_session: start, registered_projects: [] });
    expect(screen.getByRole("button", { name: "New session" })).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "New session" }));
    expect(start).toHaveBeenCalledExactlyOnceWith();
  });
  it("explains a disabled discovered group while allowing another folder to be chosen", () => {
    const reason = "No saved sessions reference this folder.";
    renderSidebar([], [], null, undefined, "project", { workspace_available: true, on_new_session: vi.fn(),
      registered_projects: [{ project_id: "saved", group_key: "/repo", folder_path: "/repo", name: "Saved repo", created_at_ms: 1,
        available: false, origin: "discovered", discovery_state: "absent", unavailable_reason: reason }] });
    expect(screen.getByRole("button", { name: "New session" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "New session in Saved repo" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "New session in Saved repo" })).toHaveAttribute("title", reason);
  });
  it("keeps provider controls in a disclosure and delegates desktop collapse", () => {
    const collapse = vi.fn();
    renderSidebar([session()], [], null, collapse);
    const disclosure = screen.getByRole("button", { name: `Providers, 1 of ${PROVIDERS.length} selected` });
    expect(disclosure).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("group", { name: "Filter by provider" })).not.toBeInTheDocument();
    fireEvent.click(disclosure);
    expect(disclosure).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("button", { name: "Codex" })).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(screen.getByRole("button", { name: "Collapse sessions" }));
    expect(collapse).toHaveBeenCalledOnce();
  });
  it("focuses visible results with arrow keys and leaves activation to the user", () => {
    const select = vi.fn();
    renderSidebar([
      session({ title: "Design", session_key: "design", updated_at_ms: Date.now() }),
      session({ title: "Build", session_key: "build", updated_at_ms: Date.now() - 1000 }),
    ], [], null, undefined, "time", { on_session_select: select });
    const search = screen.getByRole("searchbox");
    const design = screen.getByRole("button", { name: /^Design,/ });
    const build = screen.getByRole("button", { name: /^Build,/ });
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(design).toHaveFocus();
    fireEvent.keyDown(design, { key: "ArrowDown" });
    expect(build).toHaveFocus();
    fireEvent.keyDown(build, { key: "ArrowUp" });
    fireEvent.keyDown(design, { key: "ArrowUp" });
    expect(search).toHaveFocus();
    expect(select).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /^Recent/ }));
    expect(screen.queryByRole("button", { name: /^Design,/ })).not.toBeInTheDocument();
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(search).toHaveFocus();
  });

  it("takes users back to the workspace and exposes its selected state", () => {
    const open = vi.fn();
    renderSidebar([], [], null, undefined, "time", { on_workspace_open: open, workspace_selected: true });
    const entry = screen.getByRole("button", { name: "Workspace" });
    expect(entry).toHaveAttribute("aria-current", "page");
    expect(screen.queryByRole("button", { name: "Dashboard" })).not.toBeInTheDocument();
    fireEvent.click(entry);
    expect(open).toHaveBeenCalledOnce();
  });

  it("offers Dashboard as a separate destination and marks it current when selected", () => {
    const open = vi.fn();
    renderSidebar([], [], null, undefined, "time", { on_workspace_open: vi.fn(), on_dashboard_open: open, dashboard_selected: true });
    const destinations = within(screen.getByRole("navigation", { name: "Viewer destinations" }));
    const dashboard = destinations.getByRole("button", { name: "Dashboard" });
    expect(dashboard).toHaveAttribute("aria-current", "page");
    expect(destinations.getByRole("button", { name: "Workspace" })).not.toHaveAttribute("aria-current");
    fireEvent.click(dashboard);
    expect(open).toHaveBeenCalledOnce();
  });

  it("lists matching subagents directly and suppresses unrelated projects and tree loads under an activity filter", () => {
    const load = vi.fn();
    const clear = vi.fn();
    renderSidebar([session({ session_key: "child", title: "Verifier", is_subagent: true, child_count: 1 })],
      [], null, undefined, "project", {
        registered_projects: [{ project_id: "empty", group_key: "empty", folder_path: "empty", name: "Empty project", available: true, created_at_ms: 1 }],
        activity_filter: "running", on_clear_activity_filter: clear, on_children_load: load,
      });
    expect(screen.getByRole("button", { name: /^subagent Verifier,/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Show 1 subagent/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: /Empty project/ })).not.toBeInTheDocument();
    expect(load).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Clear activity filter: Running" }));
    expect(clear).toHaveBeenCalledOnce();
  });

  it.each([
    ["running", "Running"],
    ["unread", "2 unread final replies"],
  ] as const)("opens the conversation from %s even when the session has an async question", (filter, label) => {
    const open = vi.fn(); const question = vi.fn();
    renderSidebar([session({
      title: "Review", is_running: true, has_unread: true, unread_final_count: 2,
      question_attention: { required_count: 0, available_count: 1 },
    })], [], null, undefined, "time", { activity_filter: filter, on_session_select: open, on_question_session_select: question });
    const row = screen.getByRole("button", { name: /^Review,/ });
    expect(within(row).getByRole("img", { name: label })).toBeInTheDocument();
    expect(within(row).queryByRole("img", { name: /^Question available/ })).not.toBeInTheDocument();
    fireEvent.click(row);
    expect(open).toHaveBeenCalledExactlyOnceWith("codex:session");
    expect(question).not.toHaveBeenCalled();
  });

  it("routes Needs input to the required question and counts only blocking questions", () => {
    const open = vi.fn(); const question = vi.fn();
    renderSidebar([session({ title: "Review", question_attention: { required_count: 1, available_count: 2 } })],
      [], null, undefined, "time", { activity_filter: "needs_input", on_session_select: open, on_question_session_select: question });
    const row = screen.getByRole("button", { name: /^Review,/ });
    expect(within(row).getByRole("img", { name: "Input required, 1 unanswered question" })).toBeInTheDocument();
    fireEvent.click(row);
    expect(question).toHaveBeenCalledExactlyOnceWith("codex:session");
    expect(open).not.toHaveBeenCalled();
  });

  it("restores expanded branches after returning from a flat activity queue", () => {
    const parent = session({ session_key: "parent", session_id: "p", title: "Plan", child_count: 1 });
    const child = session({ session_key: "worker", session_id: "w", title: "Worker", parent_session_id: "p", is_subagent: true, is_running: true });
    const children = new Map([[parent.session_key, { sessions: [child], next_cursor: null, is_loading: false, is_loading_more: false, error: null }]]);
    const load = vi.fn(); const release = vi.fn();
    function ActivitySidebar() {
      const [filtered, setFiltered] = useState(false);
      return <><button onClick={() => setFiltered(true)}>View running</button>
        <Sidebar sessions={filtered ? [child] : [parent]} session_children={children} search=""
          selected_session_key={null} enabled_providers={new Set(["codex"])} error={null}
          source_errors={[]} pending_providers={[]} is_loading={false} is_loading_more={false} has_more={false}
          activity_filter={filtered ? "running" : "all"} on_clear_activity_filter={() => setFiltered(false)}
          on_children_load={load} on_children_release={release} on_children_load_more={vi.fn()} on_children_retry={vi.fn()}
          on_provider_toggle={vi.fn()} on_load_more={vi.fn()} on_session_select={vi.fn()} on_retry={vi.fn()} on_search_change={vi.fn()} />
      </>;
    }
    render(<ActivitySidebar />);
    fireEvent.click(screen.getByRole("button", { name: /^Show 1 subagent/ }));
    expect(load).toHaveBeenCalledExactlyOnceWith("parent");
    fireEvent.click(screen.getByRole("button", { name: "View running" }));
    expect(release).toHaveBeenCalledExactlyOnceWith("parent");
    expect(screen.queryByRole("button", { name: /^Hide 1 subagent/ })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^subagent Worker/ })).toHaveTextContent("Subagent");
    expect(load).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Clear activity filter: Running" }));
    expect(screen.getByRole("button", { name: /^Hide 1 subagent/ })).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("button", { name: /^subagent Worker/ })).toBeInTheDocument();
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("keeps async question attention visible beside running state and unread replies", () => {
    const { rerender } = renderSidebar([session({ is_running: true, question_attention: { required_count: 0, available_count: 2 } })]);
    expect(screen.getByRole("img", { name: "Question available, 2 unanswered questions" })).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "Running" })).toBeInTheDocument();
    rerender(<Sidebar enabled_providers={new Set(["codex"])} error={null} has_more={false} is_loading={false} is_loading_more={false}
      on_children_load={vi.fn()} on_children_load_more={vi.fn()} on_children_retry={vi.fn()} on_load_more={vi.fn()}
      on_provider_toggle={vi.fn()} on_retry={vi.fn()} on_search_change={vi.fn()} on_session_select={vi.fn()}
      search="" session_children={new Map()} selected_session_key={null} sessions={[session({
        is_running: true, has_unread: true, unread_final_count: 1, question_attention: { required_count: 1, available_count: 0 },
      })]} source_errors={[]} pending_providers={[]} />);
    expect(screen.getByRole("img", { name: "Input required, 1 unanswered question" })).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "1 unread final reply" })).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: "Running" })).not.toBeInTheDocument();
  });
  it.each([["workbuddy", "WorkBuddy"], ["grok", "Grok Build"]] as const)("offers %s as a provider filter", (provider, label) => {
    const toggle = vi.fn();
    renderSidebar([], [], null, undefined, "time", { on_provider_toggle: toggle });

    fireEvent.click(screen.getByRole("button", { name: /^Providers,/ }));
    const filter = screen.getByRole("button", { name: label });
    expect(filter).toHaveAttribute("data-provider", provider);
    expect(filter).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(filter);
    expect(toggle).toHaveBeenCalledExactlyOnceWith(provider);
  });

  it("shows an explicit cold-index state instead of treating it as an empty catalog", () => {
    renderSidebar([], ["codex"]);

    expect(screen.getByText("Finding sessions")).toBeInTheDocument();
    expect(screen.getByText("Indexing Codex. Known sessions will appear here shortly."))
      .toBeInTheDocument();
    expect(screen.queryByText("No sessions found")).not.toBeInTheDocument();
  });

  it("keeps indexed rows visible when a catalog refresh fails", () => {
    renderSidebar([session({ title: "Indexed session" })], [], "local index is temporarily unavailable");

    expect(screen.getByRole("alert")).toHaveTextContent("Couldn’t refresh the session list");
    expect(screen.getByRole("alert")).toHaveTextContent("local index is temporarily unavailable");
    expect(screen.getByText("Indexed session")).toBeInTheDocument();
  });

  it("shows separate title, main assistant preview, and project lines in time view", () => {
    renderSidebar([session({ title: "Storage discussion", preview: "Original user prompt", latest_assistant_preview: "\nUse **SQLite** [locally](https://example.com).\nExtra details stay in the conversation." })]);
    const row = screen.getByRole("button", { name: /Storage discussion, Codex session/ });
    expect(within(row).getByText("Use SQLite locally.")).toHaveClass("session-row__preview");
    expect(within(row).getByText("Use SQLite locally.")).not.toHaveClass("sr-only");
    expect(within(row).getByText("Storage discussion")).toHaveClass("session-row__title");
    expect(within(row).getByText("Viewer")).toHaveClass("session-row__project");
    expect(within(row).queryByText(/Extra details/)).not.toBeInTheDocument();
    expect(within(row).queryByText("Original user prompt")).not.toBeInTheDocument();
  });

  it("shows project-grouped titles and providers without repeating the project or preview", () => {
    renderSidebar([session({ title: "Storage discussion", latest_assistant_preview: "Use SQLite locally." })], [], null, undefined, "project");
    const row = screen.getByRole("button", { name: /Storage discussion, Codex session/ });
    expect(within(row).getByText("Storage discussion")).toHaveClass("session-row__title");
    expect(within(row).queryByText("Use SQLite locally.")).not.toBeInTheDocument();
    expect(within(row).queryByText("Viewer")).not.toBeInTheDocument();
  });

  it("renders title fallbacks while keeping the full session id discoverable", () => {
    const titledId = "01991dce-7f6a-7000-8000-000000000001";
    const previewId = "abcdef01-2345-6789-abcd-ef0123456789";
    const untitledId = "12345678-90ab-cdef-1234-567890abcdef";

    renderSidebar([
      session({
        session_key: "codex:titled",
        session_id: titledId,
        title: "Provider title",
        preview: "First prompt should not win",
      }),
      session({
        session_key: "codex:preview",
        session_id: previewId,
        preview: "First user prompt",
      }),
      session({
        session_key: "codex:untitled",
        session_id: untitledId,
        title: "  ",
        preview: "\n\t",
      }),
    ]);

    const titled = screen.getByRole("button", {
      name: `Provider title, Codex session ${titledId}`,
    });
    expect(within(titled).getByText("Provider title")).toHaveClass("session-row__title");
    expect(within(titled).queryByText("First prompt should not win")).not.toBeInTheDocument();
    expect(within(titled).getByText("Codex")).toHaveClass("session-row__provider");
    expect(within(titled).queryByText(titledId)).not.toBeInTheDocument();
    expect(titled).toHaveAttribute("title", `Provider title\nCodex · Viewer\n${titledId}`);

    const preview = screen.getByRole("button", {
      name: `First user prompt, Codex session ${previewId}`,
    });
    expect(within(preview).getByText("First user prompt")).toHaveClass("session-row__title");
    expect(within(preview).getByText("Codex")).toHaveClass("session-row__provider");
    expect(preview).toHaveAttribute("title", `First user prompt\nCodex · Viewer\n${previewId}`);

    const untitled = screen.getByRole("button", {
      name: `Untitled session, Codex session ${untitledId}`,
    });
    expect(within(untitled).getByText("Untitled session")).toHaveClass("session-row__title");
    expect(within(untitled).getByText("Codex")).toHaveClass("session-row__provider");
    expect(untitled).toHaveAttribute("title", `Untitled session\nCodex · Viewer\n${untitledId}`);
  });

  it("loads missing child metadata only after an expansion commits", async () => {
    const onChildrenLoad = vi.fn();
    const parent = session({
      session_key: "codex:parent",
      session_id: "parent-0000",
      title: "Root task",
      child_count: 1,
    });

    render(
      <Sidebar
        enabled_providers={new Set(["codex"])}
        error={null}
        has_more={false}
        is_loading={false}
        is_loading_more={false}
        on_children_load={onChildrenLoad}
        on_children_load_more={vi.fn()}
        on_children_retry={vi.fn()}
        on_load_more={vi.fn()}
        on_provider_toggle={vi.fn()}
        on_retry={vi.fn()}
        on_search_change={vi.fn()}
        on_session_select={vi.fn()}
        search=""
        session_children={new Map()}
        selected_session_key={null}
        sessions={[parent]}
        source_errors={[]}
        pending_providers={[]}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Show 1 subagent for Root task" }));
    await waitFor(() => expect(onChildrenLoad).toHaveBeenCalledWith(parent.session_key));
  });

  it("renders cached nested subagents as independently selectable tree items", () => {
    const onChildrenLoad = vi.fn();
    const onSessionSelect = vi.fn();
    const onChildrenRelease = vi.fn();
    const parent = session({
      session_key: "codex:parent",
      session_id: "parent-0000",
      title: "Root task",
      child_count: 1,
    });
    const child = session({
      session_key: "codex:child",
      session_id: "child-0000",
      parent_session_id: "parent-0000",
      is_subagent: true,
      title: null,
      agent_nickname: "Hubble",
      agent_path: "/root/researcher",
    });

    render(
      <Sidebar
        enabled_providers={new Set(["codex"])}
        error={null}
        has_more={false}
        is_loading={false}
        is_loading_more={false}
        on_children_load={onChildrenLoad}
        on_children_release={onChildrenRelease}
        on_children_load_more={vi.fn()}
        on_children_retry={vi.fn()}
        on_load_more={vi.fn()}
        on_provider_toggle={vi.fn()}
        on_retry={vi.fn()}
        on_search_change={vi.fn()}
        on_session_select={onSessionSelect}
        search=""
        session_children={new Map([[
          parent.session_key,
          {
            sessions: [child],
            next_cursor: null,
            is_loading: false,
            is_loading_more: false,
            error: null,
          },
        ]])}
        selected_session_key={null}
        sessions={[parent]}
        source_errors={[]}
        pending_providers={[]}
      />,
    );

    expect(screen.queryByRole("button", { name: /subagent Hubble/i })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Show 1 subagent for Root task" }));
    expect(onChildrenLoad).toHaveBeenCalledExactlyOnceWith(parent.session_key);

    const childRow = screen.getByRole("button", {
      name: `subagent Hubble, Codex session ${child.session_id}`,
    });
    expect(childRow).toHaveTextContent("/root/researcher");
    fireEvent.click(childRow);
    expect(onSessionSelect).toHaveBeenCalledWith(child.session_key);
    fireEvent.click(screen.getByRole("button", { name: "Hide 1 subagent for Root task" }));
    expect(onChildrenRelease).toHaveBeenCalledExactlyOnceWith(parent.session_key);
  });
});

describe("Sidebar unread activity", () => {
  it("shows running status, then the accumulated final-reply count, then clears the cue", () => {
    const running = session({ is_running: true, has_unread: true, unread_final_count: 3 });
    renderSidebar([running]);
    expect(screen.getByRole("img", { name: "Running" })).toHaveTextContent("Running");
    expect(screen.queryByRole("img", { name: /unread/ })).not.toBeInTheDocument();
    cleanup();
    renderSidebar([{ ...running, is_running: false }]);
    expect(screen.getByRole("img", { name: "3 unread final replies" })).toHaveTextContent("3");
    expect(screen.queryByRole("img", { name: "Running" })).not.toBeInTheDocument();
    cleanup();
    renderSidebar([{ ...running, is_running: false, has_unread: false, unread_final_count: 0 }]);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
  });

  it("prioritizes a running descendant over an unread parent", () => {
    renderSidebar([session({ has_running_descendant: true, has_unread: true, unread_final_count: 2 })]);
    expect(screen.getByRole("img", { name: "Subagent running" })).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: /unread/ })).not.toBeInTheDocument();
  });

  it("renders an accessible indicator for a directly unread session", () => {
    const unread = session({
      session_key: "codex:unread",
      session_id: "unread-0000",
      title: "Needs attention",
      has_unread: true,
    });

    renderSidebar([unread]);

    const row = screen.getByRole("button", {
      name: "Needs attention, Codex session unread-0000, 1 unread final reply",
    });
    const dot = within(row).getByRole("img", { name: "1 unread final reply" });

    expect(row).toHaveAttribute("data-unread", "true");
    expect(dot).toHaveTextContent("New reply");
  });

  it("counts only the parent’s own replies even when an older server reports descendant attention", () => {
    renderSidebar([session({ title: "Parent", has_unread: true, unread_final_count: 1,
      has_unread_descendant: true, unread_descendant_count: 2 })]);
    expect(screen.getByRole("img", { name: "1 unread final reply" })).toHaveTextContent("New reply");
    expect(screen.queryByRole("img", { name: /3 unread/ })).not.toBeInTheDocument();
  });

  it("ignores legacy descendant counts on a parent while showing the child’s own unread replies", () => {
    const parent = session({
      session_key: "codex:parent",
      session_id: "parent-0000",
      title: "Root task",
      child_count: 1,
      has_unread_descendant: true,
      unread_descendant_count: 2,
    });
    const child = session({
      session_key: "codex:child",
      session_id: "child-0000",
      parent_session_id: parent.session_id,
      is_subagent: true,
      agent_nickname: "Hubble",
      has_unread: true,
    });

    render(
      <Sidebar
        enabled_providers={new Set(["codex"])}
        error={null}
        has_more={false}
        is_loading={false}
        is_loading_more={false}
        on_children_load={vi.fn()}
        on_children_load_more={vi.fn()}
        on_children_retry={vi.fn()}
        on_load_more={vi.fn()}
        on_provider_toggle={vi.fn()}
        on_retry={vi.fn()}
        on_search_change={vi.fn()}
        on_session_select={vi.fn()}
        search=""
        session_children={new Map([[
          parent.session_key,
          {
            sessions: [child],
            next_cursor: null,
            is_loading: false,
            is_loading_more: false,
            error: null,
          },
        ]])}
        selected_session_key={null}
        sessions={[parent]}
        source_errors={[]}
        pending_providers={[]}
      />,
    );

    const parentRow = screen.getByRole("button", {
      name: "Root task, Codex session parent-0000",
    });
    expect(parentRow).not.toHaveAttribute("data-unread");
    expect(within(parentRow).queryByRole("img", { name: /unread/ })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Show 1 subagent for Root task" }));

    const childRow = screen.getByRole("button", {
      name: "subagent Hubble, Codex session child-0000, 1 unread final reply",
    });
    expect(within(childRow).getByRole("img", { name: "1 unread final reply" }))
      .toHaveTextContent("New reply");
  });
});
