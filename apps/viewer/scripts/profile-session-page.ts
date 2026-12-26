// Runs only in the profiler's isolated browser. Never return response bodies,
// selectors containing event keys, or any text from the conversation.
export type Action = "inbox" | "open" | "replay" | "earlier" | "newer" | "work" | "inspect";

interface Sample {
  action: Action;
  commit_ms?: number;
  frame_ms?: number;
  stream_ms?: number;
  stream_items?: number;
  rows?: number;
  prompts?: number;
  max_frame_gap_ms: number;
}

declare global {
  interface Window {
    sessionProbe: {
      begin: (action: Action, element?: Element) => void;
      ready: () => boolean;
      frame: FrameRequestCallback;
      report: () => Sample & {
        api_requests: number;
        open_requests: number;
        open_start_ms?: number;
        first_open_ms?: number;
        response_bytes: number;
        nodes: number;
      };
    };
  }
}

export function installProbe() {
  let started = 0;
  let previous_frame = 0;
  let sample: Sample = { action: "inbox", max_frame_gap_ms: 0 };
  let first: Element | null = null;
  let last: Element | null = null;
  let previous_text: string | null = null;
  let work_id = "";
  let count = 0;
  let prompts = 0;
  let previous_window: string | null | undefined;

  // The browser transport decodes SSE messages with JSON.parse. Observe a
  // session update before React processes it, without retaining the payload.
  const parse = JSON.parse;
  JSON.parse = function (text, reviver) {
    const result = parse(text, reviver);
    if (sample.action === "replay" && sample.stream_ms === undefined &&
        result?.state_hash && result.session_key && Array.isArray(result.items) && result.items.length > 0) {
      sample.stream_ms = Math.round(performance.now() - started);
      sample.stream_items = result.items.length;
    }
    return result;
  };

  window.sessionProbe = {
    begin(action, element) {
      performance.clearResourceTimings();
      work_id = element?.getAttribute("aria-controls") ?? "";
      const rows = document.querySelectorAll(".timeline > [data-reading-slot]");
      first = rows[0];
      last = rows[rows.length - 1];
      previous_text = action === "replay" ? last?.textContent ?? null : null;
      count = rows.length;
      prompts = document.querySelectorAll("[data-reading-prompt]").length;
      previous_window = document.querySelector(".timeline")?.getAttribute("data-reading-window");
      started = performance.now();
      previous_frame = started;
      sample = { action, max_frame_gap_ms: 0 };
    },
    ready() { return sample.frame_ms !== undefined; },
    frame(time) {
      if (sample.frame_ms === undefined && previous_frame) {
        sample.max_frame_gap_ms = Math.max(sample.max_frame_gap_ms, Math.round(time - previous_frame));
      }
      previous_frame = time;
      requestAnimationFrame(window.sessionProbe.frame);
    },
    report() {
      const requests = (performance.getEntriesByType("resource") as PerformanceResourceTiming[])
        .filter((entry) => entry.startTime >= started && new URL(entry.name).pathname.startsWith("/api/v1/"));
      const opens = requests.filter((entry) => new URL(entry.name).pathname === "/api/v1/open_session");
      return {
        ...sample,
        api_requests: requests.length,
        open_requests: opens.length,
        open_start_ms: opens.length ? Math.round(Math.min(...opens.map((entry) => entry.startTime)) - started) : undefined,
        first_open_ms: opens.length ? Math.round(Math.min(...opens.map((entry) => entry.responseEnd)) - started) : undefined,
        response_bytes: opens.reduce((sum, entry) => sum + entry.decodedBodySize, 0),
        nodes: document.getElementsByTagName("*").length,
      };
    },
  };

  requestAnimationFrame(window.sessionProbe.frame);
  new MutationObserver(() => {
    if (sample.commit_ms !== undefined) return;
    const rows = document.querySelectorAll(".timeline > [data-reading-slot]");
    const prompt_count = document.querySelectorAll("[data-reading-prompt]").length;
    const cursor = document.querySelector(".timeline")?.getAttribute("data-reading-window");
    const moved = cursor && cursor !== previous_window;
    switch (sample.action) {
      case "inbox":
        if (!document.querySelector(".inbox-row")) return;
        break;
      case "open":
        if (!rows.length && !document.querySelector(".timeline .event-filter-notice")) return;
        break;
      case "replay":
        if (sample.stream_ms === undefined || (rows.length === count && rows[rows.length - 1] === last &&
            previous_text === last?.textContent)) return;
        break;
      case "earlier":
        if (!moved && (!rows.length || (prompt_count <= prompts && rows[0] === first))) return;
        break;
      case "newer":
        if (!moved && (!rows.length || rows[rows.length - 1] === last)) return;
        break;
      case "work":
        if (!document.getElementById(work_id)?.matches(":not([hidden])")) return;
        if (!document.getElementById(work_id)?.querySelector(".trajectory-section__events, .trajectory-section__empty")) return;
        break;
      case "inspect":
        if (!document.querySelector(".inspector [role=tabpanel]")) return;
        break;
    }
    previous_text = null;
    first = last = null;
    sample.commit_ms = Math.round(performance.now() - started);
    sample.rows = rows.length;
    sample.prompts = prompt_count;
    // Estimate the first frame opportunity after the DOM change.
    const current = sample;
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (current === sample) sample.frame_ms = Math.round(performance.now() - started);
    }));
  }).observe(document, { subtree: true, childList: true, characterData: true, attributes: true,
    attributeFilter: ["hidden", "data-reading-window"] });
}
