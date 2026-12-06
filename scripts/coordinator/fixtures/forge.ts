import { strict as assert } from "node:assert";
import { existsSync, readFileSync, realpathSync } from "node:fs";

const slug = "fixture-owner/swarm-reviews";
const repository = { id: 8675309, full_name: slug };
const repoRoute = `repos/${slug}`;
const pullsRoute = `${repoRoute}/pulls`;
const pullRoute = `${pullsRoute}/7`;
const pullSearch = `${pullsRoute}?state=all&head=${encodeURIComponent("fixture-owner:export-a")}&per_page=100`;
const reviewUrl = `https://github.com/${slug}/pull/7`;
const reviewsRoute = `${pullRoute}/reviews`;
const reviewCommentsRoute = `${pullRoute}/comments?per_page=100`;
const diffMedia = "application/vnd.github.diff";
const reviewMarker = /<!-- tokn-swarm-review:([a-f0-9-]{36}) -->\s*$/;
const reviewRelease = /^\/review-readback\/([a-f0-9-]{36})\/release$/;
const mergeRoute = `${pullRoute}/merge-async`;
const gitCommitRoute = `${repoRoute}/git/commits/`;
const checkRunRoute = `${repoRoute}/check-runs/`;
const pullTitle = "Verify the native export revision";
const pullBody = "Synthetic worker review body supplied by the pilot.";
const origin = "http://127.0.0.1:7671";
const worker = "/fixture/workspaces/export-a";
const primary = "/fixture/workspaces/swarm-git";
const remote = "/fixture/workspaces/swarm-remote.git";
const failedCheckOverride = "/tmp/swarm-recovery-failing-sha";
const shaPattern = /^[0-9a-f]{40}$/;
const check_url = "https://forge.invalid/SWARM_CI_FORGE_ONLY_CHECK_URL";
const status_url = "https://forge.invalid/SWARM_CI_FORGE_ONLY_STATUS_URL";
const fixtureTokenPrefix = "swarm-fixture-token-";
const users = new Map([
  ["pilot", { id: 101, login: "pilot" }],
  ["reviewer", { id: 102, login: "reviewer" }],
  ["observer", { id: 103, login: "observer" }],
]);

type ApiRequest = {
  actor: string;
  method: string;
  endpoint: string;
  input: Record<string, unknown> | null;
  paginate: boolean;
  include: boolean;
  accept: string;
  using_token: boolean;
};

type ApiResponse = { status: number; body: unknown; raw?: boolean; lost?: boolean };
type OpenedPull = { actor: string; number: number; base: string; head: string; request_id: string; body: string };
type Review = {
  actor: string;
  user: { id: number; login: string };
  commit_id: string;
  state: "COMMENTED" | "CHANGES_REQUESTED" | "APPROVED";
  id: number;
  body: string;
  html_url: string;
};
type MergeCase = "exact" | "base_moved" | "readback_failure" | "poll_failure" | "blocked_ci";
type MergeAttempt = { uuid: string; actor: string; base: string; head: string; status: 202 };
type PreflightHold = { state: "armed" | "waiting" | "released"; base_sha: string; head_sha: string };
type PinnedCompare = { base_sha: string; head_sha: string; state: "armed" | "waiting" | "released" };
type CiInspectionHold = "armed" | "waiting" | "released";

function git(path: string, ...args: string[]): string {
  const output = Bun.spawnSync([
    "git", "-C", path, "-c", "user.name=Swarm Fixture", "-c", "user.email=swarm-fixture@example.invalid",
    "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", ...args,
  ], { stderr: "pipe" });
  assert.equal(output.exitCode, 0, `${args[0]} failed: ${output.stderr.toString()}`);
  return output.stdout.toString();
}

function ref(path: string, name: string): string {
  const value = git(path, "rev-parse", "--verify", name).trim();
  assert.match(value, shaPattern);
  return value;
}

function conclusion(head: string): "failure" | "success" {
  assert.match(head, shaPattern);
  if (existsSync(failedCheckOverride) && readFileSync(failedCheckOverride, "utf8").trim() === head) return "failure";
  return git(remote, "show", `${head}:fixture.txt`) === "PASS\n" ? "success" : "failure";
}

function inlineComments(original_head: string, head: string) {
  const advanced = original_head !== head;
  const comment = (id: number, body: string, original_commit_id: string) => ({
    id, body, original_commit_id, commit_id: head, path: "fixture.txt", pull_request_review_id: 22300,
    user: users.get("pilot"), html_url: `${reviewUrl}#discussion_r${id}`,
  });
  const original = {
    ...comment(22301, "SWARM_INLINE_FORGE_ONLY_ORIGINAL", original_head),
    subject_type: "line", side: "RIGHT", line: advanced ? null : 1, original_line: 1,
    position: advanced ? null : 1, original_position: 1,
  };
  const file = { ...comment(22302, "SWARM_INLINE_FORGE_ONLY_FILE", original_head), subject_type: "file" };
  if (!advanced) return [[original], [file]];
  const revised = {
    ...comment(22303, "SWARM_INLINE_FORGE_ONLY_REVISED", head),
    subject_type: "line", side: "RIGHT", line: 1, original_line: 1, position: 1, original_position: 1,
  };
  return [[original, file], [revised]];
}

function serve(checkout: string, merge_case: MergeCase, reported_review_decisions: boolean, ci_inspection: boolean,
  merge_revalidation: boolean, review_revalidation: boolean) {
  const workspace_review_actions = process.env.SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS === "1";
  assert.equal(realpathSync(checkout), worker);
  assert.equal(realpathSync(primary), primary);
  const commonDirectory = (path: string) => git(path, "rev-parse", "--path-format=absolute", "--git-common-dir").trim();
  assert.equal(commonDirectory(worker), commonDirectory(primary), "Fixture worktrees are in different repositories");
  assert.equal(git(primary, "symbolic-ref", "HEAD").trim(), "refs/heads/dev");
  assert.equal(git(remote, "rev-parse", "--is-bare-repository").trim(), "true");
  const original = { base: ref(remote, "refs/heads/dev"), head: ref(worker, "refs/heads/export-a") };
  assert.notEqual(original.base, original.head, "Expected a separate failing feature commit");
  assert.equal(git(worker, "show", `${original.head}:fixture.txt`), "FAIL\n");
  assert.equal(git(remote, "for-each-ref", "--format=%(refname)", "refs/heads/export-a"), "",
    "The feature branch must be published by Swarm, not seeded by the fixture");

  const requests: ApiRequest[] = [];
  const checks: { head_sha: string; conclusion: string }[] = [];
  const git_commit_reads: { actor: string; sha: string; status: number }[] = [];
  const merge_attempts: MergeAttempt[] = [];
  const merge_polls: { actor: string; uuid: string; status: number; decision?: "failed" | "merged" }[] = [];
  const pullAttempts: { actor: string; status: number }[] = [];
  const reviews = new Map<string, Review>();
  const heldReviews = new Set<string>();
  const lostReviewResponses: string[] = [];
  const inline_comment_reads: { actor: string; head_sha: string; status: number }[] = [];
  const pull_diff_reads: { actor: string; base_sha: string; head_sha: string }[] = [];
  const ci_inspection_reads: { actor: string; endpoint: string; status: number }[] = [];
  let opened: OpenedPull | undefined;
  let lostCreateResponses = 0;
  let stalePullReadbacks = 0;
  let approval: Review | undefined;
  let rejected_admission: string | undefined;
  let merge: { sha: string; base: string; head: string; actor: string } | undefined;
  let moved_base: string | undefined;
  let pinnedCompare: PinnedCompare | undefined;
  let releasePinnedCompare: (() => void) | undefined;
  let inline_comment_race: "armed" | "comments_read" | "revision_changed" | null = null;
  let ci_inspection_hold: CiInspectionHold | null = null;
  let releaseCiInspection: (() => void) | undefined;
  let merge_revalidation_hold: PreflightHold | undefined;
  let releaseMergeRevalidation: (() => void) | undefined;
  let review_revalidation_hold: PreflightHold | undefined;
  let releaseReviewRevalidation: (() => void) | undefined;

  function describeCheckRun(id: number, selected: string) {
    const duplicate = id === 4;
    return {
      id, name: "Export fixture check", head_sha: selected, status: "completed", conclusion: conclusion(selected),
      details_url: duplicate ? `${check_url}_SECOND` : check_url,
      output: {
        title: duplicate ? "SWARM_CI_FORGE_ONLY_TITLE_SECOND" : "SWARM_CI_FORGE_ONLY_TITLE",
        summary: duplicate ? "SWARM_CI_FORGE_ONLY_SUMMARY_SECOND" : "SWARM_CI_FORGE_ONLY_SUMMARY",
        text: duplicate ? "SWARM_CI_FORGE_ONLY_LOG_SECOND" : "SWARM_CI_FORGE_ONLY_LOG",
        annotations_url: "https://forge.invalid/SWARM_CI_FORGE_ONLY_ANNOTATIONS",
      },
    };
  }

  function describePull() {
    assert(opened);
    return {
      number: opened.number, title: pullTitle, body: opened.body, html_url: reviewUrl, state: merge ? "closed" : "open",
      draft: false, merged: Boolean(merge), merge_commit_sha: merge?.sha ?? null,
      base: { ref: "dev", sha: ref(remote, "refs/heads/dev"), repo: repository },
      head: { ref: "export-a", sha: ref(remote, "refs/heads/export-a"), repo: repository },
    };
  }

  function verifyRequest(request: ApiRequest): ApiResponse {
    const { actor, method, endpoint, input, paginate, include, accept, using_token } = request;
    const account = users.get(actor);
    assert(account, "Missing fixture actor");
    const user = actor === "reviewer" && reported_review_decisions
      ? { ...account, login: "SWARM_FORGE_PRIVATE_REVIEWER" }
      : account;
    assert(["GET", "POST", "PUT"].includes(method));
    assert.equal(typeof endpoint, "string");
    const requestBudget = 256 + (ci_inspection ? 64 : 0) + (merge_revalidation ? 48 : 0) +
      (review_revalidation ? 24 : 0) + (workspace_review_actions ? 96 : 0);
    assert(requests.length < requestBudget, "Exhausted fixture request budget");
    requests.push(request);
    const response = (body: unknown, status = 200): ApiResponse => ({ status, body });
    const pages = (page: unknown) => {
      assert(paginate && !include, "Paginated fixture read did not use --paginate --slurp");
      return response([page]);
    };
    if (method === "GET" && endpoint === "user") return response(user);
    if (method === "GET" && endpoint === repoRoute) return response(repository);
    if (method === "GET" && endpoint === pullSearch) return pages(opened ? [describePull()] : []);
    if (method === "POST" && endpoint === pullsRoute) {
      assert(include && input, "PR creation must use a JSON stdin envelope with HTTP status");
      assert.deepEqual(Object.keys(input).sort(), ["base", "body", "head", "title"]);
      assert.equal(input.title, pullTitle);
      assert.equal(input.base, "dev");
      assert(input.head === "export-a" || input.head === "fixture-owner:export-a");
      assert.equal(typeof input.body, "string");
      const marker = /<!-- tokn-swarm-open-pr:([a-f0-9-]{36}) -->\s*$/.exec(input.body as string);
      assert(marker && (input.body as string).slice(0, marker.index).trimEnd() === pullBody);
      if (actor === "observer") {
        pullAttempts.push({ actor, status: 403 });
        return response({ message: "Resource not accessible with the fixture read-only account" }, 403);
      }
      assert.equal(actor, "pilot", "Only the owning fixture account may create the PR");
      assert(!opened, "Retried PR creation instead of recovering its existing marker");
      const base = ref(remote, "refs/heads/dev");
      const head = ref(remote, "refs/heads/export-a");
      assert.deepEqual({ base, head }, original);
      opened = { actor, number: 7, base, head, request_id: marker[1], body: input.body as string };
      pullAttempts.push({ actor, status: 201 });
      lostCreateResponses++;
      return { status: 201, body: describePull(), lost: true };
    }
    if (!opened) return response({ message: "Pull request does not exist" }, 404);
    const head = ref(remote, "refs/heads/export-a");
    const base = ref(remote, "refs/heads/dev");
    if (method === "GET" && endpoint === pullRoute) {
      if (accept === diffMedia) {
        assert(using_token && !paginate && !include, "Exact PR patch reads must use the local review credential");
        pull_diff_reads.push({ actor, base_sha: base, head_sha: head });
        return { status: 200, raw: true, body: git(remote, "diff", "--no-ext-diff", `${base}...${head}`, "--", "fixture.txt") };
      }
      const pull = describePull();
      if (inline_comment_race === "comments_read" && actor === "reviewer") {
        // Return an actual retained commit as a short-lived PR movement during the read.
        // The Git refs stay fixed so the next test starts from the verified revised head.
        pull.head.sha = original.head;
        inline_comment_race = "revision_changed";
      }
      if (lostCreateResponses === 1 && stalePullReadbacks === 0) {
        // Keep the filtered list and bare refs exact. Only this full readback is stale.
        pull.head.sha = original.base;
        stalePullReadbacks++;
      }
      return response(pull);
    }
    if (method === "GET" && endpoint === `${reviewsRoute}?per_page=100`) {
      return pages([...reviews].filter(([request]) => !heldReviews.has(request)).map(([, review]) => review));
    }
    if (method === "GET" && endpoint === reviewCommentsRoute) {
      assert(using_token && paginate && !include && input === null, "Inline comment reads need the pinned review credential");
      const status = actor === "reviewer" ? 200 : 403;
      inline_comment_reads.push({ actor, head_sha: head, status });
      if (status !== 200) return response({ message: "Fixture token cannot read inline comments" }, status);
      if (inline_comment_race === "armed") inline_comment_race = "comments_read";
      return response(inlineComments(original.head, head));
    }
    if (method === "GET" && endpoint.startsWith(gitCommitRoute)) {
      const sha = endpoint.slice(gitCommitRoute.length);
      assert(!paginate && !include, "Git commit lookup must use an ordinary read");
      assert.match(sha, shaPattern);
      assert(merge && sha === merge.sha, "Requested Git data for a different commit from the squash");
      if (merge_case === "readback_failure" && git_commit_reads.length === 0) {
        git_commit_reads.push({ actor, sha, status: 503 });
        return response({ message: "Temporary fixture Git data outage" }, 503);
      }
      git_commit_reads.push({ actor, sha, status: 200 });
      const [actual, ...parents] = git(remote, "rev-list", "--parents", "-n", "1", sha).trim().split(" ");
      assert.equal(actual, sha);
      return response({ sha, parents: parents.map((parent) => ({ sha: parent })) });
    }
    if (method === "GET" && endpoint.startsWith(checkRunRoute)) {
      assert(ci_inspection && using_token && !paginate && !include && input === null,
        "Check details require the pinned review credential and exact ID");
      const id = Number(endpoint.slice(checkRunRoute.length));
      const found = [1, 4].includes(id) || (id === 2 && head !== original.head);
      const status = actor !== "reviewer" ? 403 : found ? 200 : 404;
      ci_inspection_reads.push({ actor, endpoint, status });
      if (status !== 200) return response({ message: "Fixture check details unavailable" }, status);
      return response(describeCheckRun(id, id === 2 ? head : original.head));
    }
    const commitRoute = /^commits\/([0-9a-f]{40})\/(check-runs\?per_page=100&filter=(?:latest|all)|status(?:es)?\?per_page=100)$/.exec(endpoint.slice(repoRoute.length + 1));
    if (method === "GET" && endpoint.startsWith(`${repoRoute}/`) && commitRoute) {
      const [, selected, route] = commitRoute;
      assert([original.head, head].includes(selected), "Requested checks for an unrelated commit");
      const inspecting = route.endsWith("filter=all") || route.startsWith("statuses?");
      if (inspecting) {
        assert(ci_inspection && using_token && input === null, "CI inspection needs the pinned credential");
        const status = actor === "reviewer" ? 200 : 403;
        ci_inspection_reads.push({ actor, endpoint, status });
        if (status !== 200) return response({ message: "Fixture token cannot inspect CI details" }, status);
      }
      if (route.startsWith("check-runs")) {
        const check = describeCheckRun(selected === original.head ? 1 : 2, selected);
        if (!inspecting) checks.push({ head_sha: selected, conclusion: check.conclusion });
        const check_runs = inspecting && selected === original.head
          ? [check, describeCheckRun(4, selected)] : [check];
        return pages({ total_count: check_runs.length, check_runs });
      }
      const statuses = selected === original.head ? [{
        id: 3,
        context: "continuous-integration/export-fixture",
        state: "error",
        target_url: status_url,
        description: "SWARM_CI_FORGE_ONLY_STATUS_DESCRIPTION",
      }] : [];
      if (inspecting) {
        const url = `https://api.github.com/${repoRoute}/statuses/${selected}`;
        const attempts = statuses.length === 0 ? [] : [
          { ...statuses[0], url, created_at: "2025-01-01T00:01:00Z" },
          { ...statuses[0], id: 5, state: "success", url, created_at: "2025-01-01T00:00:00Z",
            description: "SWARM_CI_FORGE_ONLY_PREVIOUS_STATUS" },
        ];
        return pages(attempts);
      }
      return pages({ sha: selected, total_count: statuses.length, statuses });
    }
    const compare = /^compare\/([0-9a-f]{40})\.\.\.([0-9a-f]{40})$/.exec(endpoint.slice(repoRoute.length + 1));
    if (method === "GET" && endpoint.startsWith(`${repoRoute}/`) && compare) {
      const [, selectedBase, selectedHead] = compare;
      assert([original.base, base].includes(selectedBase) && [original.head, head].includes(selectedHead));
      return { status: 200, raw: true, body: git(remote, "diff", "--no-ext-diff", `${selectedBase}...${selectedHead}`, "--", "fixture.txt") };
    }
    if (method === "POST" && endpoint === reviewsRoute) {
      assert.equal(actor, "reviewer", "Only the distinct fixture reviewer can submit these reviews");
      if (review_revalidation) assert(using_token, "Review submission must use the fixed reviewer credential");
      assert(include && !merge && input && input.commit_id === head && typeof input.body === "string");
      assert.deepEqual(Object.keys(input).sort(), ["body", "commit_id", "event"]);
      const marker = reviewMarker.exec(input.body);
      assert(marker && !reviews.has(marker[1]), "The review POST missed its marker or was duplicated");
      const request_id = marker[1];
      const isApproval = input.event === "APPROVE";
      const historicalEvent = reported_review_decisions ? "REQUEST_CHANGES" : "COMMENT";
      if (isApproval) {
        assert(!approval && head !== original.head && conclusion(head) === "success", "Reviewer tried to duplicate an approval or approve failing CI");
        if (workspace_review_actions) assert(using_token, "Viewer approval must use the fixed reviewer credential");
      } else {
        assert(input.event === historicalEvent && head === original.head && reviews.size === 0, "Expected one review on the original head");
      }
      const historicalNote = `SWARM_REVIEW_RECEIPT_HISTORICAL_${historicalEvent}`;
      const approval_note = workspace_review_actions ? "" : "SWARM_REVIEW_RECEIPT_EXACT_APPROVAL";
      const note = isApproval ? approval_note : historicalNote;
      assert.equal(input.body.slice(0, marker.index).trimEnd(), note);
      const id = isApproval ? 12345 : 12344;
      const historicalState = reported_review_decisions ? "CHANGES_REQUESTED" : "COMMENTED";
      const review: Review = { actor, user, commit_id: head, state: isApproval ? "APPROVED" : historicalState, id,
        body: input.body, html_url: `${reviewUrl}#pullrequestreview-${id}` };
      reviews.set(request_id, review);
      if (isApproval) approval = review;
      // Store the submitted review before dropping the response. Hold its list readback
      // until the scenario records that the client cannot yet confirm the review.
      heldReviews.add(request_id);
      lostReviewResponses.push(request_id);
      return { ...response(review), lost: true };
    }
    if (method === "PUT" && endpoint === mergeRoute) {
      assert.equal(actor, "reviewer", "Only the approving reviewer may request the fixture merge");
      if (merge_revalidation || workspace_review_actions) assert(using_token, "Merge must use the fixed reviewer credential");
      const previous = merge_attempts.at(-1);
      assert(include && !merge && (!previous || (merge_case === "blocked_ci" &&
        merge_attempts.length === 1 && previous.uuid === rejected_admission)), "Duplicate merge submission");
      assert(approval?.actor === actor && approval.commit_id === head, "Merge missed exact reviewer approval");
      if (merge_case !== "blocked_ci") assert.equal(conclusion(head), "success", "Merge missed passing CI");
      assert.deepEqual(input, { sha: head, merge_method: "squash", merge_action: "direct_merge", bypass_rules: false });
      assert.equal(base, original.base, "The fixture base moved before merge admission");
      if (merge_case === "base_moved") {
        assert.equal(ref(primary, "refs/heads/dev"), base);
        git(primary, "commit", "--allow-empty", "-m", "test: advance dev after review preflight");
        moved_base = ref(primary, "refs/heads/dev");
        assert.notEqual(moved_base, base);
        git(primary, "push", "--quiet", remote, moved_base + ":refs/heads/dev");
        assert.equal(ref(remote, "refs/heads/export-a"), head);
      }
      const pending: MergeAttempt = { uuid: crypto.randomUUID(), base: moved_base ?? base, head, actor, status: 202 };
      merge_attempts.push(pending);
      return response({ status: "pending", details: { uuid: pending.uuid, expected_head_sha: head,
        merge_method: "squash", merge_action: "direct_merge", bypass_rules: false } }, 202);
    }
    const pending = merge_attempts.find(({ uuid }) => endpoint === `${mergeRoute}/${uuid}`);
    if (method === "GET" && pending) {
      assert(include && actor === pending.actor, "Merge poll missed its exact actor and admission");
      if (merge_revalidation || workspace_review_actions) assert(using_token, "Recovery must use the fixed originating credential");
      if (merge_case === "blocked_ci" && pending === merge_attempts[0]) {
        if (!rejected_admission) {
          assert(head === pending.head && base === pending.base, "Git refs changed before CI enforcement");
          assert.equal(conclusion(pending.head), "failure", "The first exact-head merge must encounter required CI failure");
          rejected_admission = pending.uuid;
        }
        merge_polls.push({ actor, uuid: pending.uuid, status: 200, decision: "failed" });
        return response({ status: "failed", details: { message: "Required check Export fixture check is failing" } });
      }
      const firstPollLost = merge_case === "poll_failure" && merge_polls.length === 0;
      const lostPollResponse = () => {
        merge_polls.push({ actor, uuid: pending.uuid, status: 503 });
        return response({ message: "Temporary fixture merge status outage" }, 503);
      };
      if (firstPollLost && merge_revalidation) return lostPollResponse();
      if (!merge) {
        assert(head === pending.head && base === pending.base, "Git refs changed after merge admission");
        if (merge_case === "blocked_ci") {
          assert.equal(conclusion(pending.head), "success", "The retry must observe required CI passing on the same head");
        }
        assert.equal(git(primary, "symbolic-ref", "HEAD").trim(), "refs/heads/dev");
        assert.equal(git(primary, "status", "--porcelain"), "", "Disposable primary checkout must be clean");
        git(primary, "merge-base", "--is-ancestor", original.base, head);
        git(primary, "merge-base", "--is-ancestor", original.base, base);
        git(primary, "merge", "--squash", "--no-commit", head);
        git(primary, "commit", "-m", "test: squash revised export fixture");
        const sha = ref(primary, "refs/heads/dev");
        assert.equal(git(primary, "rev-list", "--parents", "-n", "1", sha).trim(), `${sha} ${base}`);
        assert.equal(git(primary, "rev-parse", `${sha}^{tree}`).trim(), git(remote, "rev-parse", `${head}^{tree}`).trim());
        assert.equal(git(primary, "show", `${sha}:fixture.txt`), "PASS\n");
        git(primary, "push", "--quiet", remote, sha + ":refs/heads/dev");
        assert.equal(ref(remote, "refs/heads/dev"), sha);
        merge = { sha, base, head, actor };
      }
      if (firstPollLost) return lostPollResponse();
      merge_polls.push({ actor, uuid: pending.uuid, status: 200, ...(merge_case === "blocked_ci" && { decision: "merged" }) });
      return response({ status: "merged", details: { sha: merge.sha } });
    }
    assert.fail(`Unexpected fixture forge operation ${method} ${endpoint}`);
  }

  Bun.serve({
    hostname: "127.0.0.1", port: 7671, maxRequestBodySize: 64 * 1024,
    async fetch(request, server) {
      const path = new URL(request.url).pathname;
      if (request.method === "GET" && path === "/ready") return Response.json({ ready: true, original });
      if (request.method === "GET" && path === "/audit") {
        return Response.json({ original, opened: opened ?? null, pull_attempts: pullAttempts,
          lost_create_responses: lostCreateResponses, stale_pull_readbacks: stalePullReadbacks,
          request_count: requests.length,
          reads: requests.filter(({ method }) => method === "GET").map(({ actor, endpoint }) => ({ actor, endpoint })),
          approval, reviews: [...reviews.values()], held_reviews: [...heldReviews], lost_review_responses: lostReviewResponses,
          merge, merge_case, moved_base: moved_base ?? null, checks, git_commit_reads,
          inline_comment_reads, inline_comment_race, pull_diff_reads,
          ci_inspection_reads, ci_inspection_hold,
          merge_revalidation_hold, review_revalidation_hold,
          merge_attempts, merge_polls, merge_admission: merge_attempts.at(-1)?.uuid ?? null,
          pinned_compare: pinnedCompare ?? null,
          writes: requests.filter(({ method }) => method !== "GET") });
      }
      if (request.method === "POST" && path === "/pinned-compare/arm") {
        if (merge_case !== "blocked_ci" || !opened || merge || pinnedCompare) return new Response(null, { status: 409 });
        const head_sha = ref(remote, "refs/heads/export-a");
        if (head_sha === original.head || conclusion(head_sha) !== "failure") return new Response(null, { status: 409 });
        pinnedCompare = { base_sha: ref(remote, "refs/heads/dev"), head_sha, state: "armed" };
        return Response.json(pinnedCompare);
      }
      if (request.method === "POST" && path === "/pinned-compare/release") {
        if (pinnedCompare?.state !== "waiting" || !releasePinnedCompare) return new Response(null, { status: 409 });
        pinnedCompare.state = "released";
        releasePinnedCompare();
        releasePinnedCompare = undefined;
        return Response.json(pinnedCompare);
      }
      if (request.method === "POST" && path === "/inline-comments/race/arm") {
        if (!opened || merge || inline_comment_race || ref(remote, "refs/heads/export-a") === original.head) {
          return new Response(null, { status: 409 });
        }
        inline_comment_race = "armed";
        return Response.json({ state: inline_comment_race });
      }
      if (request.method === "POST" && path === "/ci-inspection/hold/arm") {
        if (!ci_inspection || !opened || ci_inspection_hold) return new Response(null, { status: 409 });
        ci_inspection_hold = "armed";
        return Response.json({ state: ci_inspection_hold });
      }
      if (request.method === "POST" && path === "/ci-inspection/hold/release") {
        if (ci_inspection_hold !== "waiting" || !releaseCiInspection) return new Response(null, { status: 409 });
        ci_inspection_hold = "released";
        releaseCiInspection();
        releaseCiInspection = undefined;
        return Response.json({ state: ci_inspection_hold });
      }
      if (request.method === "POST" && path === "/merge-revalidation/arm") {
        if (!merge_revalidation || !opened || !approval || merge_attempts.length || merge_revalidation_hold) {
          return new Response(null, { status: 409 });
        }
        const base_sha = ref(remote, "refs/heads/dev");
        const head_sha = ref(remote, "refs/heads/export-a");
        if (approval.commit_id !== head_sha || conclusion(head_sha) !== "success") {
          return new Response(null, { status: 409 });
        }
        merge_revalidation_hold = { state: "armed", base_sha, head_sha };
        return Response.json(merge_revalidation_hold);
      }
      if (request.method === "POST" && path === "/merge-revalidation/release") {
        if (merge_revalidation_hold?.state !== "waiting" || !releaseMergeRevalidation) {
          return new Response(null, { status: 409 });
        }
        merge_revalidation_hold.state = "released";
        releaseMergeRevalidation();
        releaseMergeRevalidation = undefined;
        return Response.json(merge_revalidation_hold);
      }
      if (request.method === "POST" && path === "/review-revalidation/arm") {
        if (!review_revalidation || !opened || merge ||
            (review_revalidation_hold && review_revalidation_hold.state !== "released")) {
          return new Response(null, { status: 409 });
        }
        const base_sha = ref(remote, "refs/heads/dev");
        const head_sha = ref(remote, "refs/heads/export-a");
        if (base_sha !== original.base || head_sha !== original.head) return new Response(null, { status: 409 });
        review_revalidation_hold = { state: "armed", base_sha, head_sha };
        return Response.json(review_revalidation_hold);
      }
      if (request.method === "POST" && path === "/review-revalidation/release") {
        if (review_revalidation_hold?.state !== "waiting" || !releaseReviewRevalidation) {
          return new Response(null, { status: 409 });
        }
        review_revalidation_hold.state = "released";
        releaseReviewRevalidation();
        releaseReviewRevalidation = undefined;
        return Response.json(review_revalidation_hold);
      }
      const release = reviewRelease.exec(path);
      if (request.method === "POST" && release) {
        if (!heldReviews.delete(release[1])) return new Response(null, { status: 404 });
        return Response.json({ released: release[1] });
      }
      if (request.method !== "POST" || path !== "/gh") return new Response(null, { status: 404 });
      try {
        const call = await request.json() as ApiRequest;
        const reply = verifyRequest(call);
        if (pinnedCompare?.state === "armed" && call.actor === "reviewer" && call.method === "GET" &&
            call.endpoint === `${repoRoute}/compare/${pinnedCompare.base_sha}...${pinnedCompare.head_sha}`) {
          server.timeout(request, 45);
          pinnedCompare.state = "waiting";
          await new Promise<void>(resolve => { releasePinnedCompare = resolve; });
        }
        if (ci_inspection_hold === "armed" && call.actor === "reviewer" && call.method === "GET" &&
            call.endpoint === `${checkRunRoute}1` && reply.status === 200) {
          server.timeout(request, 45);
          ci_inspection_hold = "waiting";
          await new Promise<void>(resolve => { releaseCiInspection = resolve; });
        }
        if (call.actor === "reviewer" && call.method === "GET" && call.endpoint === pullRoute &&
            call.accept !== diffMedia && reply.status === 200) {
          if (merge_revalidation_hold?.state === "armed") {
            assert(call.using_token, "Merge preflight must use the fixed reviewer credential");
            server.timeout(request, 45);
            merge_revalidation_hold.state = "waiting";
            await new Promise<void>(resolve => { releaseMergeRevalidation = resolve; });
          } else if (review_revalidation_hold?.state === "armed") {
            assert(call.using_token, "Review preflight must use the fixed reviewer credential");
            const pull = reply.body as ReturnType<typeof describePull>;
            assert.equal(pull.state, "open");
            assert.equal(pull.base.sha, review_revalidation_hold.base_sha);
            assert.equal(pull.head.sha, review_revalidation_hold.head_sha);
            server.timeout(request, 45);
            review_revalidation_hold.state = "waiting";
            await new Promise<void>(resolve => { releaseReviewRevalidation = resolve; });
          }
        }
        return Response.json(reply);
      } catch (error) {
        console.error(error);
        return Response.json({ error: String(error) }, { status: 422 });
      }
    },
  });
}

async function cli(argv: string[]) {
  const value = (flag: string) => argv[argv.indexOf(flag) + 1];
  const authToken = argv[0] === "auth";
  if (authToken) {
    assert.deepEqual(argv, ["auth", "token", "--hostname", "github.com"]);
  } else {
    assert.equal(argv[0], "api", "Only the local forge API and auth token commands are emulated");
  }
  assert.equal(value("--hostname"), "github.com");
  let actor = process.env.SWARM_FIXTURE_FORGE_ACTOR;
  const token = authToken ? undefined : process.env.GH_TOKEN || process.env.GITHUB_TOKEN;
  if (token) {
    assert(token.startsWith(fixtureTokenPrefix), "Unexpected credential in the local forge fixture");
    actor = token.slice(fixtureTokenPrefix.length);
    assert(users.has(actor), "Unexpected credential in the local forge fixture");
  }
  if (!actor) await Bun.write("/tmp/swarm-forge-without-actor", "attempted\n");
  assert(actor && users.has(actor), "Set a fixture-only actor name");
  if (authToken) {
    process.stdout.write(`${fixtureTokenPrefix}${actor}\n`);
    return;
  }
  const method = value("--method");
  const endpoint = argv.at(-1);
  const include = argv.includes("--include");
  const paginate = argv.includes("--paginate") && argv.includes("--slurp");
  const input = argv.includes("--input") ? JSON.parse(await Bun.stdin.text()) : null;
  const accept = value("-H");
  assert(accept.startsWith("Accept: "), "Expected an explicit GitHub media type");
  const res = await fetch(`${origin}/gh`, {
    method: "POST", redirect: "error", headers: { "content-type": "application/json" },
    body: JSON.stringify({ actor, method, endpoint, include, paginate, input,
      accept: accept.slice("Accept: ".length), using_token: Boolean(token) }),
  });
  const output = await res.json() as ApiResponse & { error?: string };
  assert(res.ok, output.error ?? `Fixture forge rejected the request (${res.status})`);
  if (output.lost) {
    assert(include && (output.status === 200 || output.status === 201));
    process.exitCode = 42;
    return;
  }
  if (include) process.stdout.write(`HTTP/2.0 ${output.status} Fixture\r\nContent-Type: application/json\r\n\r\n`);
  process.stdout.write(output.raw ? String(output.body) : JSON.stringify(output.body));
  if (output.status >= 400) process.exitCode = 1;
}

const args = process.argv.slice(2);
if (args[0] === "--serve") {
  const [, checkout, merge_case, reported_review_decisions, ci_inspection, merge_revalidation, review_revalidation] = args;
  assert.equal(args.length, 7);
  assert(merge_case === "exact" || merge_case === "base_moved" || merge_case === "readback_failure" ||
    merge_case === "poll_failure" || merge_case === "blocked_ci");
  assert(reported_review_decisions === "0" || reported_review_decisions === "1");
  assert(ci_inspection === "0" || ci_inspection === "1");
  assert(merge_revalidation === "0" || (merge_revalidation === "1" && merge_case === "poll_failure"));
  assert(review_revalidation === "0" || review_revalidation === "1");
  serve(checkout, merge_case, reported_review_decisions === "1", ci_inspection === "1", merge_revalidation === "1",
    review_revalidation === "1");
} else {
  await cli(args);
}
