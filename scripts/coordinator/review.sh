# Sourced by test-coordinator-docker.sh after the coordination scenario.
run_swarm_review() (
  if [[ ${transport_mode:-loopback} == ssh ]]; then
    source "$scenario_dir/ssh-review-watch.sh"
  fi
  source "$scenario_dir/review-action-receipts.sh"
  if [[ $reported_review_decisions == 1 ]]; then
    source "$scenario_dir/reported-review-decisions.sh"
  fi
  if [[ $verified_integration_close == 1 ]]; then
    source "$scenario_dir/verified-integration-close.sh"
  fi
  if [[ $workspace_integration_close == 1 ]]; then
    source "$scenario_dir/workspace-integration-close.sh"
  fi
  if [[ $pinned_review_handoff == 1 ]]; then
    source "$scenario_dir/pinned-review-handoff.sh"
  fi
  if [[ $merge_status_check == 1 || $merge_revalidation == 1 || $workspace_review_actions == 1 ]]; then
    source "$scenario_dir/merge-status.sh"
  fi
  if [[ $merge_revalidation == 1 ]]; then
    source "$scenario_dir/merge-revalidation.sh"
  fi
  if [[ $ci_inspection == 1 ]]; then
    source "$scenario_dir/ci-inspection.sh"
  fi
  source "$scenario_dir/review-comments.sh"
  source "$scenario_dir/review-feedback-receipts.sh"
  if [[ $workspace_review == 1 ]]; then
    source "$scenario_dir/workspace-review.sh"
  fi
  if [[ $workspace_review_actions == 1 ]]; then
    source "$scenario_dir/workspace-review-actions.sh"
  fi
  feedback_routed=true
  if [[ $manual_feedback_recovery == 1 ]]; then
    feedback_routed=false
    source "$scenario_dir/manual-feedback-recovery.sh"
  fi
  checkout=/fixture/workspaces/export-a
  primary=/fixture/workspaces/swarm-git
  bare_path=/fixture/workspaces/swarm-remote.git
  feature_ref=refs/heads/export-a
  transport_log=/tmp/swarm-publish-transport.log
  note=SWARM_REVIEW_FEEDBACK_EXACTLY_ONCE
  reply=SWARM_REVIEW_PRIVATE_FEEDBACK_REPLY
  plain_note=SWARM_ROUTE_IGNORES_PLAIN_REVIEWER_NOTE
  wrong_note=SWARM_ROUTE_IGNORES_OTHER_REVIEWER
  stale_note=SWARM_ROUTE_IGNORES_STALE_CHECKOUT
  commit_title='test: Grok corrects the fixture'
  commit_command="git -C '$checkout' -c user.name='Swarm Fixture' -c user.email=swarm-fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --only -m '$commit_title' -- fixture.txt"
  ci_failures='{"checks":[{"source":"check_run","label":"Export fixture check","conclusion":"failure"},{"source":"commit_status","label":"continuous-integration/export-fixture","conclusion":"error"}],"omitted_count":0}'

  as_pilot() { SWARM_FIXTURE_FORGE_ACTOR=pilot project "$owner" "$@"; }
  as_reviewer() { SWARM_FIXTURE_FORGE_ACTOR=reviewer project "$reviewer" "$@"; }
  as_observer() { SWARM_FIXTURE_FORGE_ACTOR=observer project "$observer" "$@"; }
  as_shared_observer() { SWARM_FIXTURE_FORGE_ACTOR= project "$observer" "$@"; }
  as_pilot_with_read_only_forge() { SWARM_FIXTURE_FORGE_ACTOR=observer project "$owner" "$@"; }
  worker_git() { docker exec "$owner" git -C "$checkout" "$@"; }
  bare_git() { docker exec "$owner" git --git-dir="$bare_path" "$@"; }
  feature_updates() { bare_git reflog show --format=%H "$feature_ref"; }
  transport() { docker exec "$owner" sh -c 'test ! -e "$1" || cat "$1"' sh "$transport_log"; }
  receive_count() { transport | awk '$0=="receive-pack" { n++ } END { print n+0 }'; }
  forge_json() {
    docker exec "$owner" /fixture/out/bun -e '
      const response = await fetch("http://127.0.0.1:7671/" + process.argv[1], { method: process.argv[2] });
      if (!response.ok) process.exit(1);
      console.log(await response.text());
    ' "$1" "${2:-GET}"
  }

  verify_squash() {
    local parent=$1 commit=$2
    test "$commit" != "$revised"
    test "$(bare_git rev-parse refs/heads/dev)" = "$commit"
    test "$(bare_git rev-list --parents -n 1 "$commit")" = "$commit $parent"
    test "$(bare_git rev-parse "$feature_ref")" = "$revised"
    test "$(bare_git rev-parse "$commit^{tree}")" = "$(bare_git rev-parse "$revised^{tree}")"
  }

  verify_merge_requests() {
    local audit=$1 parent=$2 commit=$3 statuses=$4 expected_puts=${5:-1}
    jq -e --arg case "$merge_case" --arg head "$revised" --arg parent "$parent" --arg commit "$commit" \
      --argjson statuses "$statuses" --argjson expected_puts "$expected_puts" '
      .merge_case == $case and .merge == {sha:$commit,base:$parent,head:$head,actor:"reviewer"} and
      (.git_commit_reads | all(.[]; .actor == "reviewer" and .sha == $commit) and map(.status) == $statuses) and
      ([.writes[] | select(.method == "PUT")] | length == $expected_puts and
        all(.[]; .actor == "reviewer" and .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7/merge-async"))
    ' "$audit" >/dev/null
  }

  expect_unverified_squash() {
    local label=$1 actual_tip
    if as_reviewer "${selected_merge[@]}" >"$evidence_dir/$label.json" 2>"$evidence_dir/$label.log"; then
      fail "Swarm reported a successful merge without verifying the selected squash parent."
    fi
    test ! -s "$evidence_dir/$label.json"
    actual_tip=$(bare_git rev-parse refs/heads/dev)
    as_reviewer job "$job" >"$evidence_dir/$label-shared.json"
    jq -e --arg base "$base" --arg head "$revised" --arg tip "$actual_tip" '
      .review.evidence | .head_sha == $head and
        (if .merged then
          (.open | not) and .base_sha == $tip and .merge_commit == $tip and .ci == "unknown"
        else
          .open and .base_sha == $base
        end)
    ' "$evidence_dir/$label-shared.json" >/dev/null
  }

  reject() {
    local output="$1" expected="$2"
    shift 2
    if "$@" >"$evidence_dir/$output" 2>&1; then
      printf 'Unexpected success in the review scenario. See %s.\n' "$output" >&2
      return 1
    fi
    grep -Eiq "$expected" "$evidence_dir/$output"
  }

  start_route() {
    as_pilot feedback-route start "$job" --from "$1" \
      --expect-base "$base" --expect-head "$old" --remote origin
  }

  queue_feedback() {
    local actor="$1" id="$2" text="$3"
    shift 3
    "$actor" feedback "$job" --expect-base "$base" --expect-head "$old" --request-id "$id" --note "$text" "$@"
  }

  no_native_input() {
    local marker="$1" client="$2" session="$3" history
    history=$(transcript "$client" "$session")
    if grep -Fq "$marker" <<<"$history"; then
      printf 'Feedback marker %s escaped its authorized route.\n' "$marker" >&2
      return 1
    fi
  }

  route_status() {
    as_pilot feedback-route status "$job" |
      jq -e --arg status "$1" --arg feedback "${2:-}" --arg action "${3:-}" '
        .status == $status and
        (if $feedback == "" then .feedback_id == null else .feedback_id == $feedback end) and
        (if $action == "" then true else .action_id == $action end)
      ' >/dev/null
  }

  pending_permission() {
    as_pilot job "$job" --local >"$evidence_dir/native-attention.json"
    jq -e --arg previous "$previous_permission" '
      [.attention.interactions[]? |
        select(.kind == "permission" and (.response_pending | not) and .interaction_id != $previous)] |
      select(length == 1) | .[0] | select(.permission_decisions | index("allow_once"))
    ' "$evidence_dir/native-attention.json" >"$evidence_dir/permission.json"
  }

  allow_worker_step() {
    local step="$1"
    wait_for 'worker permission' 180 0.25 pending_permission
    jq -e '.details | fromjson | .input | select(type == "object")' \
      "$evidence_dir/permission.json" >"$evidence_dir/permission-input.json"
    test "$(worker_git rev-parse HEAD)" = "$old"
    case "$step" in
      edit)
        test "$(docker exec "$owner" cat "$checkout/fixture.txt")" = FAIL
        jq -e --arg path "$checkout/fixture.txt" '
          (if has("variant") then .variant == "Write" else true end) and (del(.variant) | length) == 2 and
          any(to_entries[]; (.key | test("path|file"; "i")) and .value == $path) and
          any(to_entries[]; (.key | test("content|text"; "i")) and .value == "PASS\n")
        ' "$evidence_dir/permission-input.json" >/dev/null
        if [[ $feedback_routed == true ]]; then
          as_pilot feedback-route status "$job" >"$evidence_dir/route-selected.json"
          action=$(jq -er --arg job "$job" --arg feedback "$feedback" '
            select(.job == $job and (.status == "delivering" or .status == "needs_reconcile") and .feedback_id == $feedback) |
            .action_id | select(test("^[a-f0-9-]{36}$"))
          ' "$evidence_dir/route-selected.json")
        fi
        wait_for 'shared worker input request' 100 0.25 worker_needs_input
        ;;
      commit)
        test "$(docker exec "$owner" cat "$checkout/fixture.txt")" = PASS
        jq -e --arg command "$commit_command" '
          .variant == "Bash" and .is_background == false and (del(.variant, .is_background) | length) == 2 and
          (.command // .cmd) == $command and .description == "Commit the corrected disposable review fixture"
        ' "$evidence_dir/permission-input.json" >/dev/null
        ;;
    esac
    previous_permission=$(jq -er .interaction_id "$evidence_dir/permission.json")
    if [[ $step == commit && ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} == 1 ]]; then
      local prefix="$evidence_dir/grok-interactive-commit" choice
      choice=$(jq -er '.permission_decisions | index("allow_once") | numbers | . + 1' "$evidence_dir/permission.json")
      verify_interactive_attention "$owner" "$reviewer" "$job" "$prefix" "$evidence_dir/native-attention.json"
      SWARM_FIXTURE_FORGE_ACTOR=pilot submit_interactive_answer "$owner" "$job" "$prefix" "$choice" \
        'Permission request' 'Allow once'
      return
    fi
    jq -ce --arg request_id "$(new_id)" --arg interaction_id "$previous_permission" '
      .attention | {type:"rpc", request_id:$request_id, runtime_id, instance_id, interaction_id:$interaction_id,
        response:{type:"permission", decision:"allow_once"}}
    ' "$evidence_dir/native-attention.json" |
      as_pilot answer "$job" | jq -e '.status == "accepted" or .status == "pending"' >/dev/null
  }

  worker_needs_input() {
    as_reviewer attention | jq -e --arg job "$job" '
      any(.items[]; .kind == "worker_needs_input" and .job.job_id == $job)
    ' >/dev/null
  }

  worktree_changed() {
    as_observer job "$job" | jq -e '.observation.worktree == "changed"' >/dev/null
  }

  review_attention() {
    local actor="$1"
    shift
    "$actor" attention | jq -e --arg job "$job" --arg kind "$1" --arg head "$2" --arg ci "$3" '
      any(.items[]; .kind == $kind and .job.job_id == $job and .pull_request.head_sha == $head and .pull_request.ci == $ci)
    ' >/dev/null
  }

  record_first_review_attention() {
    local stage=$1 before
    local prefix="$evidence_dir/first-review-$stage"
    before=$(forge_json audit | jq -er .request_count)
    as_shared_observer attention >"$prefix-attention.json"
    as_shared_observer task export-a >"$prefix-task.json"
    if [[ $stage == unobserved ]]; then
      SWARM_FIXTURE_PROJECT_TEXT=1 as_shared_observer attention >"$prefix-attention.txt"
      grep -Fq 'fixture-owner/swarm-reviews #7' "$prefix-attention.txt"
      grep -Fq 'CI unobserved' "$prefix-attention.txt"
    fi
    test "$(forge_json audit | jq -er .request_count)" = "$before"
    docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor

    jq -es --arg stage "$stage" --arg job "$job" --arg base "$base" --arg head "$old" '
      def pull: {repository:"fixture-owner/swarm-reviews", number:7};
      def review_item:
        [(.attention // .).items[] | select(.job.job_id == $job and .pull_request != null)] |
        length == 1 and (.[0] |
          .next_action.runner_only == false and
          (if $stage == "unobserved" then
            .kind == "review_unobserved" and .pull_request == pull and
            .next_action.args == ["project","review",$job]
          else
            .kind == "ci_failing" and
            (.pull_request | {repository,number} == pull and .base_sha == $base and .head_sha == $head and .ci == "failing") and
            .next_action.args == ["project","review",$job,"--expect-base",$base,"--expect-head",$head,"--diff"]
          end));
      all(.[]; review_item) and (.[1].reviews | length == 1 and (.[0] |
        .job == $job and (.link | {repository,number}) == pull and
        (if $stage == "unobserved" then .epoch == 0 and .evidence == null
         else .epoch == 1 and (.evidence | .base_sha == $base and .head_sha == $head and .ci == "failing") end)))
    ' "$prefix-attention.json" "$prefix-task.json" >/dev/null
    verify_task_view_redaction "$prefix-attention.json"
    verify_task_view_redaction "$prefix-task.json"
  }

  verify_task_view_redaction() {
    local view=$1
    local -a private_markers=(
      -e /fixture/workspaces/ -e /fixture/reviewer-private/
      -e "$worker" -e "$other_worker" -e "$recipient_worker" -e "$pilot_native" -e "$reviewer_native"
      -e SWARM_CI_FORGE_ONLY_ -e SWARM_HANDOFF_ -e DOCKER_HANDOFF_ -e "$reply" -e "$note"
    )
    jq -es '
      all(.[] | .. | objects;
        (has("native_session_id") or has("session_id") or has("session_key") or has("daemon_request_id") or
          has("runner_id") or has("git_common_dir") or has("body")) | not)
    ' "$view" >/dev/null
    if grep -Fq "${private_markers[@]}" -- "$view"; then
      fail 'The task view exposed private runner, peer, or forge data.'
    fi
  }

  verify_export_a_task_trace() {
    local view=$1 member=$2
    jq -e --arg member "$member" --arg job "$job" --arg pilot "$pilot_id" --arg artifact "$verification_artifact" \
      --arg base "$base" --arg admitted "$old" '
      . as $task |
      .member_id == $member and .project_id != null and
      (.revision | type == "number") and (.board_revision | type == "number") and
      (.task | .id == "export-a" and .assignee == "pilot" and .prompt == "Create synthetic export A." and .handoffs == []) and
      .job_owners == {($pilot):"pilot"} and
      (.jobs | length == 1 and (.[0] | .id == $job and .task == "export-a" and .owner == $pilot and .provider == "grok" and
        (.target | .repository == "fixture-owner/swarm-reviews" and .branch == "export-a" and
          .head == $admitted and .base_ref == "refs/heads/dev" and .base_head == $base) and
        (.observation | .has_session and .worktree == "clean"))) and
      (.reviews | length == 1 and (.[0] | .job == $job and
        (.link | .repository == "fixture-owner/swarm-reviews" and .number == 7 and .base_branch == "dev" and .head_branch == "export-a"))) and
      (.artifacts | all(.[]; .task == "export-a") and any(.[]; .id == $artifact and .author == $pilot)) and
      (.attention | .project_id == $task.project_id and .member_id == $member and .revision == $task.revision and
        all(.items[]; .job.task == "export-a" and .job.job_id == $job))
    ' "$view" >/dev/null
    verify_task_view_redaction "$view"
  }

  verify_open_task_review() {
    local view=$1 head=$2 state=$3 kind=$4 expected=$5
    jq -e --arg job "$job" --arg base "$base" --arg head "$head" --arg state "$state" --arg kind "$kind" \
      --argjson expected "$expected" '
      def exact: .base_sha == $base and .head_sha == $head and .ci == $state and .failure_diagnostics == $expected;
      .task.completion == null and (.reviews[0].evidence | .open and (.merged | not) and exact) and
      any(.attention.items[]; .kind == $kind and (.pull_request | .number == 7 and exact) and
        (.next_action | (.runner_only | not) and
          .args == ["project","review",$job,"--expect-base",$base,"--expect-head",$head,"--diff"])) and
      (if $state == "passing" then
        all(.attention.items[]; .kind != "ci_failing" and .pull_request.failure_diagnostics == null)
      else true end)
    ' "$view" >/dev/null
  }

  verify_export_b_task_trace() {
    local view=$1
    jq -e --arg reviewer "$reviewer_id" --arg pilot "$pilot_id" --arg old_job "$other_job" --arg new_job "$verified_job" \
      --arg artifact "$verification_report" --arg head "$old" '
      .member_id == $reviewer and
      (.task | .id == "export-b" and .assignee == "reviewer" and any(.handoffs[]; .from == "pilot" and .to == "reviewer" and
        (.note | contains("DOCKER_VERIFY_EXPORT_A " + $head)))) and
      .job_owners == {($pilot):"pilot",($reviewer):"reviewer"} and
      (.jobs | length == 2 and all(.[]; .task == "export-b") and
        any(.[]; .id == $old_job and .owner == $pilot and .target.branch == "export-b") and
        any(.[]; .id == $new_job and .owner == $reviewer and .target.branch == "export-b-follow-up")) and
      .reviews == [] and all(.attention.items[]; .job.task == "export-b") and
      (.artifacts | all(.[]; .task == "export-b") and any(.[]; .id == $artifact and .author == $reviewer))
    ' "$view" >/dev/null
    verify_task_view_redaction "$view"
  }

  resume_task_view() {
    local view=$1 head=$2 after watch_pid
    local stream="$evidence_dir/task-watch-after-restart.jsonl"
    after=$(jq -er '.revision | numbers' "$evidence_dir/task-before-restart.json")
    SWARM_FIXTURE_PROJECT_TIMEOUT=30 as_shared_observer task export-a --watch --after "$after" </dev/null \
      >"$stream" 2>"$evidence_dir/task-watch-after-restart.log" &
    watch_pid=$!
    wait_for 'the resumed task watch shows the passing revision' 80 0.25 private_watch_event "$stream" '
      .task.id == "export-a" and .revision > $after and
        any(.reviews[]; .job == $job and .evidence.head_sha == $head and .evidence.ci == "passing")
    ' --arg job "$job" --arg head "$head" --argjson after "$after"
    kill "$watch_pid" 2>/dev/null || true
    wait "$watch_pid" 2>/dev/null || true
    jq -ces --arg job "$job" --arg head "$head" --argjson after "$after" '
      first(.[] | select(.task.id == "export-a" and .revision > $after and
        any(.reviews[]; .job == $job and .evidence.head_sha == $head and .evidence.ci == "passing")))
    ' "$stream" >"$view"
  }

  record_shared_ci() {
    local phase=$1 head=$2 state=$3 kind=ci_failing expected=${4:-$ci_failures}
    local attention="$evidence_dir/attention-$phase.json" timeline="$evidence_dir/timeline-ci-$phase.json"
    local snapshot="$evidence_dir/ci-snapshot-$phase.json" before after label
    local task_view="$evidence_dir/task-$phase.json"
    if [[ $state == passing ]]; then
      kind=open_review
      expected=null
    fi

    docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
    before=$(forge_json audit | jq -er .request_count)
    as_shared_observer attention >"$attention"
    as_shared_observer timeline export-a --after "$timeline_start" >"$timeline"
    as_shared_observer status >"$snapshot"
    case $phase in
      before-restart)
        as_shared_observer task export-a >"$task_view"
        ;;
      passing-after-restart)
        resume_task_view "$task_view" "$head"
        ;;
    esac
    if [[ $phase == after-restart ]]; then
      SWARM_FIXTURE_PROJECT_TEXT=1 as_shared_observer attention >"$evidence_dir/ci-attention.txt"
      SWARM_FIXTURE_PROJECT_TEXT=1 as_shared_observer timeline export-a --after "$timeline_start" >"$evidence_dir/ci-timeline.txt"
      SWARM_FIXTURE_PROJECT_TEXT=1 as_shared_observer task export-a >"$evidence_dir/task-after-restart.txt"
      grep -Fq -- "$job" "$evidence_dir/task-after-restart.txt"
      for label in 'Export fixture check' 'continuous-integration/export-fixture'; do
        grep -Fq -- "$label" "$evidence_dir/ci-attention.txt"
        grep -Fq -- "$label" "$evidence_dir/ci-timeline.txt"
        grep -Fq -- "$label" "$evidence_dir/task-after-restart.txt"
      done
      if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$evidence_dir/ci-attention.txt" "$evidence_dir/ci-timeline.txt" "$evidence_dir/task-after-restart.txt"; then
        fail 'Shared project text exposed forge-only CI details.'
      fi
    fi
    after=$(forge_json audit | jq -er .request_count)
    test "$before" = "$after"
    docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
    if [[ -f "$task_view" ]]; then
      verify_export_a_task_trace "$task_view" "$(jq -er .member_id "$attention")"
      verify_open_task_review "$task_view" "$head" "$state" "$kind" "$expected"
    fi

    jq -e --arg job "$job" --arg base "$base" --arg head "$head" --arg kind "$kind" --arg state "$state" \
      --argjson expected "$expected" '
      any(.items[]; .kind == $kind and .job.job_id == $job and
        (.pull_request | .base_sha == $base and .head_sha == $head and .ci == $state and .failure_diagnostics == $expected)) and
      (if $state == "passing" then all(.items[]; .job.job_id != $job or
        (.kind != "ci_failing" and .pull_request.failure_diagnostics == null)) else true end)
    ' "$attention" >/dev/null
    jq -e --arg job "$job" --arg base "$base" --arg head "$head" --arg state "$state" --argjson expected "$expected" '
      any(.reviews[]; .job == $job and
        (.evidence | .base_sha == $base and .head_sha == $head and .ci == $state and .failure_diagnostics == $expected))
    ' "$snapshot" >/dev/null
    jq -e --arg job "$job" --arg base "$base" --arg old "$old" --arg head "$head" --arg state "$state" \
      --argjson failure "$ci_failures" --argjson expected "$expected" '
      def diagnostics($sha; $ci; $details):
        .kind == "review_updated" and .job == $job and
          (.evidence | .base_sha == $base and .head_sha == $sha and .ci == $ci and .failure_diagnostics == $details);
      .history_gap == false and any(.events[]; diagnostics($old; "failing"; $failure)) and
        any(.events[]; diagnostics($head; $state; $expected))
    ' "$timeline" >/dev/null
    if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$attention" "$timeline" "$snapshot"; then
      fail 'Shared CI diagnostics exposed forge-only details.'
    fi
    jq -n --arg head "$head" --argjson count "$after" '
      {head_sha:$head, forge_request_count:$count, observer_forge_requests:0}
    ' >"$evidence_dir/ci-observer-$phase.json"
  }

  record_review_history() {
    local phase=$1 actor=$2
    local prefix="$evidence_dir/review-history-$phase"
    local compare='repos/fixture-owner/swarm-reviews/compare/'
    "as_$actor" status >"$prefix-project-before.json"
    forge_json audit >"$prefix-forge-before.json"
    "as_$actor" review-history "$job" >"$prefix.json"
    "as_$actor" review-history "$job" --epoch "$epoch" --diff >"$prefix-diff.json"
    forge_json audit >"$prefix-forge-after.json"
    "as_$actor" status >"$prefix-project-after.json"

    jq -es --arg job "$job" --arg base "$base" --arg head "$revised" '
      .[0] as $initial | .[1] as $project | .[2] as $history | .[3] as $historical |
      ($project.reviews[] | select(.job == $job)) as $current |
      $history.link == $initial.shared.link and $history.link == $current.link and
      $history.current_epoch == ($initial.shared.epoch + 1) and $current.epoch == $history.current_epoch and
      ($current.evidence | .base_sha == $base and .head_sha == $head and .ci == "passing") and
      $history.revisions == [
        ($current | {epoch, evidence}), ($initial.shared | {epoch, evidence})
      ] and
      $historical.link == $history.link and $historical.current_epoch == $history.current_epoch and
      $historical.revision == $history.revisions[1] and $historical.diff == $initial.snapshot.diff and
      ($historical.diff | split("\n") | index("-BASE") != null and index("+FAIL") != null and index("+PASS") == null)
    ' "$evidence_dir/failed-review.json" "$prefix-project-before.json" "$prefix.json" "$prefix-diff.json" >/dev/null
    verify_task_view_redaction "$prefix.json"
    verify_task_view_redaction "$prefix-diff.json"

    # Each live runner report advances both its job revision and the project activity revision.
    jq -es '
      def unchanged: {project_id, board_revision, reviews, jobs: [.jobs[].id],
        activity: (.revision - ([.jobs[].revision] | add))};
      (.[0] | unchanged) == (.[1] | unchanged)
    ' "$prefix-project-before.json" "$prefix-project-after.json" >/dev/null
    jq -es --arg actor "$actor" --arg prefix "$compare" --arg commits "$base...$old" '
      .[0] as $before | .[1] as $after |
      $after.writes == $before.writes and
      ($after.reads[($before.reads | length):] | map(select(.endpoint | startswith($prefix)))) ==
        [{actor:$actor, endpoint:($prefix + $commits)}]
    ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
  }

  record_merged_task_views() {
    local before after actor client member view
    before=$(forge_json audit | jq -er .request_count)
    for actor in pilot reviewer; do
      if [[ $actor == pilot ]]; then
        client=$owner
        member=$pilot_id
      else
        client=$reviewer
        member=$reviewer_id
      fi
      view="$evidence_dir/task-merged-$actor.json"
      SWARM_FIXTURE_FORGE_ACTOR= project "$client" task export-a >"$view"
      docker exec "$client" test ! -e /tmp/swarm-forge-without-actor
      verify_export_a_task_trace "$view" "$member"
      jq -e --arg head "$revised" --arg merge "$merged" '
        .task.completion.by == "pilot" and .jobs[0].observation.head == $head and
        (.reviews[0].evidence | .merged and (.open | not) and .base_sha == $merge and .head_sha == $head and
          .merge_commit == $merge and .failure_diagnostics == null) and
        all(.attention.items[]; .kind != "ci_failing" and .kind != "open_review")
      ' "$view" >/dev/null
      if [[ $verified_integration_close == 1 ]]; then
        jq -es '.[0] == .[1].integration_completion' "$evidence_dir/integration-close.json" "$view" >/dev/null
      fi
    done
    SWARM_FIXTURE_FORGE_ACTOR= project "$reviewer" task export-b >"$evidence_dir/task-handoff-reviewer.json"
    docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
    verify_export_b_task_trace "$evidence_dir/task-handoff-reviewer.json"
    after=$(forge_json audit | jq -er .request_count)
    test "$before" = "$after"
  }

  blocked_merge_git_state() {
    bare_git show-ref --heads
    bare_git reflog show --format=%H refs/heads/dev
    docker exec "$owner" git -C "$primary" worktree list --porcelain
    worker_git status --porcelain
  }

  pinned_compare_waiting() {
    local before=$1 parked=$2
    forge_json audit >"$parked" || return 1
    jq -es --arg base "$base" --arg head "$revised" '
      .[0] as $before | .[1] |
      .pinned_compare == {base_sha:$base,head_sha:$head,state:"waiting"} and
      .checks[($before.checks | length):] == [{head_sha:$head,conclusion:"failure"}] and
      ([.reads[($before.reads | length):][] | select(.actor == "reviewer") | .endpoint] |
        any(.[]; contains("/commits/" + $head + "/check-runs?")) and
        any(.[]; contains("/commits/" + $head + "/status?")))
    ' "$before" "$parked" >/dev/null
  }

  exercise_pinned_compare() {
    local override=$1 prefix="$evidence_dir/pinned-compare" reviewer_pid
    local -a selected=(review "$job" --expect-base "$base" --expect-head "$revised")
    forge_json audit >"$prefix-before.json"
    forge_json pinned-compare/arm POST >"$prefix-arm.json"
    as_reviewer "${selected[@]}" --diff </dev/null >"$prefix-review.json" 2>"$prefix-review.log" &
    reviewer_pid=$!
    wait_for 'the pinned reviewer sampled failing CI and is waiting on the exact diff' 80 0.25 \
      pinned_compare_waiting "$prefix-before.json" "$prefix-parked.json"
    test ! -s "$prefix-review.json"

    docker exec "$owner" rm -- "$override"
    as_pilot "${selected[@]}" >"$evidence_dir/merge-required-check-green.json"
    as_shared_observer job "$job" >"$prefix-winning-job.json"
    jq -es '
      .[0].shared as $before | .[1].review as $winner |
      $before.evidence.ci == "failing" and $winner.evidence.ci == "passing" and
      $winner.link == $before.link and $winner.epoch == $before.epoch and
      $winner.evidence.base_sha == $before.evidence.base_sha and $winner.evidence.head_sha == $before.evidence.head_sha and
      $winner.revision == ($before.revision + 1)
    ' "$evidence_dir/merge-required-check-red.json" "$prefix-winning-job.json" >/dev/null

    forge_json pinned-compare/release POST >"$prefix-release.json"
    wait "$reviewer_pid" || fail 'The pinned review could not recover after a same-epoch CI update.'
    as_shared_observer job "$job" >"$prefix-final-job.json"
    jq -es --arg head "$revised" '
      .[0].review as $winner | .[2] as $view | .[4].shared as $published |
      .[1].review == $winner and $view.shared == $published and $view.checks_superseded == true and
      ([$winner,$published] | map({link,revision,epoch,evidence}) | .[0] == .[1]) and
      $view.snapshot.diff == .[3].snapshot.diff and
      ($view.snapshot.checks | .head_sha == $head and any(.runs[]; .name == "Export fixture check" and .conclusion == "failure"))
    ' "$prefix-winning-job.json" "$prefix-final-job.json" "$prefix-review.json" \
      "$evidence_dir/passing-review.json" "$evidence_dir/merge-required-check-green.json" >/dev/null
    forge_json audit >"$prefix-after.json"
    jq -es --arg base "$base" --arg head "$revised" '
      .[0] as $before | .[1] |
      .pinned_compare == {base_sha:$base,head_sha:$head,state:"released"} and .writes == $before.writes and
      ([.reads[($before.reads | length):][] | select(.endpoint | contains("/compare/"))] ==
        [{actor:"reviewer",endpoint:("repos/fixture-owner/swarm-reviews/compare/" + $base + "..." + $head)}])
    ' "$prefix-before.json" "$prefix-after.json" >/dev/null
    printf '%s\n' 'The pinned diff remained readable after the other teammate published newer CI for the same revision.'
  }

  exercise_required_check() {
    local override=/tmp/swarm-recovery-failing-sha
    local denied_audit="$evidence_dir/merge-required-check-audit.json"
    local check_failure expected_epoch
    expected_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
    check_failure=$(jq -c '.checks |= map(select(.source == "check_run"))' <<<"$ci_failures")
    blocked_merge_git_state >"$evidence_dir/merge-required-check-git-before.txt"
    bare_git reflog show --format=%H refs/heads/dev >"$evidence_dir/merge-required-check-dev-before.txt"
    docker exec "$owner" sh -eu -c 'test ! -e "$1"; printf "%s\n" "$2" >"$1"' sh "$override" "$revised"
    record_shared_ci merge-required-check-stale "$revised" passing

    expect_unverified_squash merge-required-check-denied
    grep -Fq 'GitHub could not merge the PR under its current requirements' "$evidence_dir/merge-required-check-denied.log"
    forge_json audit >"$denied_audit"
    jq -e --arg base "$base" --arg head "$revised" '
      .merge_admission as $uuid |
      .merge_case == "blocked_ci" and ($uuid | test("^[a-f0-9-]{36}$")) and
      .merge == null and .git_commit_reads == [] and
      .merge_attempts == [{actor:"reviewer",uuid:$uuid,head:$head,base:$base,status:202}] and
      (.merge_polls | map({actor,uuid,status,decision})) == [{actor:"reviewer",uuid:$uuid,status:200,decision:"failed"}] and
      .approval.actor == "reviewer" and .approval.commit_id == $head and
      ([.writes[] | select(.method == "PUT") | [.actor,.endpoint]] ==
        [["reviewer","repos/fixture-owner/swarm-reviews/pulls/7/merge-async"]])
    ' "$denied_audit" >/dev/null
    blocked_merge_git_state >"$evidence_dir/merge-required-check-git-after.txt"
    cmp "$evidence_dir/merge-required-check-git-before.txt" "$evidence_dir/merge-required-check-git-after.txt"
    test "$(bare_git rev-parse refs/heads/dev)" = "$base"
    test "$(bare_git rev-parse "$feature_ref")" = "$revised"
    test "$(worker_git rev-parse HEAD)" = "$revised"

    as_reviewer review "$job" --expect-base "$base" --expect-head "$revised" >"$evidence_dir/merge-required-check-red.json"
    jq -e --arg base "$base" --arg head "$revised" --argjson epoch "$expected_epoch" --argjson failure "$check_failure" '
      .shared.epoch == $epoch and
      (.shared.evidence | .open and (.merged | not) and .base_sha == $base and .head_sha == $head and
        .ci == "failing" and .failure_diagnostics == $failure) and
      any(.snapshot.reviews[]; .state == "APPROVED" and .commit_id == $head)
    ' "$evidence_dir/merge-required-check-red.json" >/dev/null
    record_shared_ci merge-required-check-red "$revised" failing "$check_failure"
    if [[ $reported_review_decisions == 1 ]]; then
      verify_reported_approval_with_blocked_ci
    fi

    exercise_pinned_compare "$override"
    jq -e --arg base "$base" --arg head "$revised" --argjson epoch "$expected_epoch" '
      .shared.epoch == $epoch and (has("checks_superseded") | not) and
      (.shared.evidence | .open and (.merged | not) and .base_sha == $base and .head_sha == $head and
        .ci == "passing" and .failure_diagnostics == null) and
      any(.snapshot.reviews[]; .state == "APPROVED" and .commit_id == $head)
    ' "$evidence_dir/merge-required-check-green.json" >/dev/null
    record_shared_ci merge-required-check-green "$revised" passing
    jq -es --arg job "$job" --arg head "$revised" --argjson failure "$check_failure" '
      def latest_review:
        [.events[] | select(.kind == "review_updated" and .job == $job and .evidence.head_sha == $head)] | last;
      (.[0] | latest_review) as $red | (.[1] | latest_review) as $green |
      $red.evidence.ci == "failing" and $red.evidence.failure_diagnostics == $failure and
      $green.evidence.ci == "passing" and $green.evidence.failure_diagnostics == null and
      $green.revision > $red.revision and $green.epoch == $red.epoch
    ' "$evidence_dir/timeline-ci-merge-required-check-red.json" \
      "$evidence_dir/timeline-ci-merge-required-check-green.json" >/dev/null
  }

  publish_revision() {
    as_pilot publish-revision "$job" --expect-base "$base" --remote origin "$@"
  }

  no_review_link() {
    as_observer status | jq -e --arg job "$job" 'all(.reviews[]; .job != $job)' >/dev/null
  }

  open_worker_pull() {
    local request fingerprint forge_before moved_base base_tree
    local -a opening=(open-pr "$job" --remote origin --base dev --commit "$old"
      --title 'Verify the native export revision' --body 'Synthetic worker review body supplied by the pilot.')
    test -z "$(bare_git for-each-ref --format='%(refname)' "$feature_ref")"
    test "$(receive_count)" -eq 0
    no_review_link

    forge_before=$(forge_json audit | jq -er .request_count)
    reject open-pr-non-owner.log 'another local runner|not available to this member' \
      as_reviewer "${opening[@]}" --expect-base "$base" --preview
    test "$(forge_json audit | jq -er .request_count)" = "$forge_before"
    test "$(receive_count)" -eq 0

    as_pilot "${opening[@]}" --expect-base "$base" --preview >"$evidence_dir/open-pr-preview.json"
    jq -e --arg base "$base" --arg old "$old" '
      (.request_id | test("^[a-f0-9-]{36}$")) and (.target_fingerprint | test("^[a-f0-9]{64}$")) and
      (.target | .repository == "fixture-owner/swarm-reviews" and .base_branch == "dev" and .head_branch == "export-a" and
        .base_sha == $base and .head_sha == $old and .remote_head == null)
    ' "$evidence_dir/open-pr-preview.json" >/dev/null
    request=$(jq -er .request_id "$evidence_dir/open-pr-preview.json")
    fingerprint=$(jq -er .target_fingerprint "$evidence_dir/open-pr-preview.json")
    local -a confirmed=("${opening[@]}" --request-id "$request" --expect-target "$fingerprint")
    test -z "$(bare_git for-each-ref --format='%(refname)' "$feature_ref")"
    test "$(receive_count)" -eq 0
    forge_json audit | jq -e '.opened == null and .writes == []' >/dev/null

    base_tree=$(worker_git rev-parse "$base^{tree}")
    moved_base=$(worker_git commit-tree "$base_tree" -p "$base" -m 'Advance the disposable base before confirmation')
    worker_git push --quiet "$bare_path" "$moved_base:refs/heads/dev"
    reject open-pr-stale-base.log 'remote base changed' as_pilot "${confirmed[@]}" --expect-base "$base"
    bare_git update-ref -m 'Restore the original fixture base' refs/heads/dev "$base" "$moved_base"
    test -z "$(bare_git for-each-ref --format='%(refname)' "$feature_ref")"
    test "$(receive_count)" -eq 0
    forge_json audit | jq -e '.opened == null and .writes == []' >/dev/null

    # The owner still has Git transfer access with a forge profile that cannot create PRs.
    reject open-pr-read-only-forge.log '403|forbidden|read-only|not accessible|rejected' \
      as_pilot_with_read_only_forge "${confirmed[@]}" --expect-base "$base"
    forge_json audit | jq -e '
      .opened == null and .pull_attempts == [{actor:"observer",status:403}] and .lost_create_responses == 0
    ' >/dev/null
    no_review_link

    reject open-pr-lost-receipt.log 'uncertain|receipt|retry|confirm|response|could not|unknown' \
      as_pilot "${confirmed[@]}" --expect-base "$base"
    forge_json audit | jq -e --arg request "$request" --arg base "$base" --arg old "$old" '
      .lost_create_responses == 1 and .stale_pull_readbacks == 0 and
      (.opened | .actor == "pilot" and .number == 7 and .request_id == $request and
        .base == $base and .head == $old and (.body | contains("<!-- tokn-swarm-open-pr:" + $request + " -->"))) and
      .pull_attempts == [{actor:"observer",status:403},{actor:"pilot",status:201}]
    ' >/dev/null
    no_review_link

    reject open-pr-stale-readback.log 'changed from the confirmed commit pair' \
      as_pilot "${confirmed[@]}" --expect-base "$base"
    no_review_link
    forge_json audit | jq -e '
      .stale_pull_readbacks == 1 and .pull_attempts == [{actor:"observer",status:403},{actor:"pilot",status:201}]
    ' >/dev/null

    as_pilot "${confirmed[@]}" --expect-base "$base" >"$evidence_dir/open-pr-recovered.json"
    as_pilot "${confirmed[@]}" --expect-base "$base" >"$evidence_dir/open-pr-replay.json"
    jq -es --arg request "$request" --arg job "$job" --arg base "$base" --arg old "$old" '
      length == 2 and .[0] == .[1] and (.[0] |
        .request_id == $request and .job == $job and
        .target.base_sha == $base and .target.head_sha == $old and
        .link.repository == "fixture-owner/swarm-reviews" and .link.number == 7 and
        .link.base_branch == "dev" and .link.head_branch == "export-a")
    ' "$evidence_dir/open-pr-recovered.json" "$evidence_dir/open-pr-replay.json" >/dev/null
    as_observer status | jq -e --arg job "$job" '
      [.reviews[] | select(.job == $job)] |
      length == 1 and (.[0].link | .repository == "fixture-owner/swarm-reviews" and .number == 7)
    ' >/dev/null
    forge_json audit | jq -e '
      .lost_create_responses == 1 and .stale_pull_readbacks == 1 and
      .pull_attempts == [{actor:"observer",status:403},{actor:"pilot",status:201}]
    ' >/dev/null
    test "$(receive_count)" -eq 1
    test "$(feature_updates)" = "$old"
    test "$(bare_git rev-parse refs/heads/dev)" = "$base"
    printf '%s\n' 'Swarm pushed the feature branch once, rejected a stale PR readback, and recovered the exact link after losing the forge response.'
  }

  docker exec -d --env "SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS=$workspace_review_actions" "$owner" sh -c '
    exec /fixture/out/bun /fixture/out/forge.ts --serve "$@" >/tmp/swarm-forge.log 2>&1
  ' sh "$checkout" "$merge_case" "$reported_review_decisions" "$ci_inspection" \
    "$merge_revalidation" "$review_revalidation"
  wait_for 'synthetic GitHub API' 40 0.25 forge_json ready >/dev/null

  base=$(worker_git rev-parse refs/heads/dev)
  old=$(worker_git rev-parse HEAD)
  test "$base" != "$old"
  test "$(worker_git branch --show-current)" = export-a
  test "$(worker_git show "$old:fixture.txt")" = FAIL
  test "$(worker_git rev-parse --path-format=absolute --git-common-dir)" = "$primary/.git"
  forge_json ready | jq -e --arg base "$base" --arg old "$old" '
    .ready == true and .original == {base:$base,head:$old}
  ' >/dev/null
  job=$(as_observer status | jq -er '[.jobs[] | select(.task == "export-a")] | select(length == 1) | .[0].id')
  other_job=$coord_job_b
  verification_proof=$(jq -ce --arg head "$old" 'select(.target_head == $head and .observed_value == "FAIL")' \
    "$evidence_dir/recipient-handoff-verification.json")
  verified_job=$(jq -er .job <<<"$verification_proof")
  verification_report=$(jq -er .artifact <<<"$verification_proof")
  test "$verified_job" != "$other_job"
  as_observer job "$verified_job" | jq -e --arg job "$verified_job" --arg reviewer "$reviewer_id" --arg base "$base" '
    .id == $job and .task == "export-b" and .owner == $reviewer and
      .target.branch == "export-b-follow-up" and .target.base_head == $base and
      .observation.has_session and .observation.status == "idle"
  ' >/dev/null
  as_reviewer artifact show "$verification_report" | jq -e --arg id "$verification_report" \
    --arg reviewer "$reviewer_id" --arg report "DOCKER_HANDOFF_WORKER_VERIFIED $old FAIL" '
    .id == $id and .task == "export-b" and .author == $reviewer and (.body | rtrimstr("\n")) == $report
  ' >/dev/null
  verification_body="Reviewer worker $verified_job observed FAIL at export A commit $old. See shared artifact $verification_report."
  verification_artifact=$(printf '%s\n' "$verification_body" |
    as_pilot artifact publish export-a --title 'Recipient worktree verification' | jq -er .id)
  as_reviewer artifact show "$verification_artifact" >"$evidence_dir/recipient-handoff-review-artifact.json"
  jq -e --arg id "$verification_artifact" --arg body "$verification_body" '
    .id == $id and .task == "export-a" and (.body | rtrimstr("\n")) == $body
  ' "$evidence_dir/recipient-handoff-review-artifact.json" >/dev/null
  worker=$(as_pilot job "$job" --local | jq -er '
    .receipt | select(.provider == "grok" and .status == "idle" and .creation_input_state == "accepted") | .session_id
  ')
  other_worker=$(as_pilot job "$other_job" --local | jq -er .receipt.session_id)
  recipient_worker=$(jq -er .receipt.session_id "$evidence_dir/recipient-handoff-worker.json")
  test "$worker" != "$pilot_native"
  test "$worker" != "$reviewer_native"
  wait_transcript "$owner" "$worker" DOCKER_WORKER_A_DONE

  as_reviewer timeline export-a >"$evidence_dir/timeline-before-review.json"
  timeline_start=$(jq -er --arg job "$job" '
    select(.task == "export-a" and .history_gap == false and
      any(.events[]; .kind == "job_admitted" and .job == $job and .provider == "grok")) |
    .through_revision | numbers
  ' "$evidence_dir/timeline-before-review.json")

  open_worker_pull
  record_first_review_attention unobserved
  initial_pushes=$(receive_count)
  as_reviewer review "$job" --expect-base "$base" --expect-head "$old" --diff >"$evidence_dir/failed-review.json"
  jq -e --arg base "$base" --arg old "$old" --argjson failure "$ci_failures" '
    .shared.link.repository == "fixture-owner/swarm-reviews" and .shared.link.number == 7 and
    .shared.link.base_branch == "dev" and .shared.link.head_branch == "export-a" and
    .shared.evidence.base_sha == $base and .shared.evidence.head_sha == $old and .shared.evidence.ci == "failing" and
    .shared.evidence.failure_diagnostics == $failure and
    .snapshot.checks.head_sha == $old and (.snapshot.diff | contains("+FAIL")) and
    any(.snapshot.checks.runs[]; .name == "Export fixture check" and
      (.details_url | contains("SWARM_CI_FORGE_ONLY_CHECK_URL"))) and
    any(.snapshot.checks.statuses[]; .context == "continuous-integration/export-fixture" and .state == "error" and
      (.target_url | contains("SWARM_CI_FORGE_ONLY_STATUS_URL")))
  ' "$evidence_dir/failed-review.json" >/dev/null
  epoch=$(jq -er .shared.epoch "$evidence_dir/failed-review.json")
  verify_initial_inline_review_comments
  record_first_review_attention sampled
  review_attention as_reviewer ci_failing "$old" failing
  if [[ $workspace_review == 1 ]]; then
    record_workspace_failing_review
  fi
  if [[ $ci_inspection == 1 ]]; then
    verify_initial_ci_inspection
  fi
  if [[ $pinned_review_handoff == 1 ]]; then
    begin_pinned_review_handoff
  fi
  if [[ $review_revalidation == 1 ]]; then
    verify_revoked_review_preflight
  fi
  historical_review="$evidence_dir/review-action-$historical_review_event"
  begin_lost_review_action "$historical_review" "$old" "$historical_review_event" "$historical_review_note"
  if [[ $reported_review_decisions == 1 ]]; then
    verify_report_unconfirmed
  fi

  record_shared_ci before-restart "$old" failing
  stop_project
  serve
  record_shared_ci after-restart "$old" failing
  if [[ $pinned_review_handoff == 1 ]]; then
    replay_initial_review_handoff
  fi
  jq -es '.[0] as $before | .[1] | .project_id == $before.project_id and
    .member_id == $before.member_id and .revision >= $before.revision' "$evidence_dir/attention-before-restart.json" \
    "$evidence_dir/attention-after-restart.json" >/dev/null
  review_attention as_reviewer ci_failing "$old" failing
  test "$(as_pilot job "$job" --local | jq -er .receipt.session_id)" = "$worker"
  printf '%s\n' 'The observer read both named CI failures from the project before and after restart with no forge requests.'

  stale=$(new_id)
  wrong=$(new_id)
  plain=$(new_id)
  feedback=$(new_id)
  reject non-owner-route.log 'another local runner|not available to this member' \
    as_reviewer feedback-route start "$job" --from observer --expect-base "$base" --expect-head "$old"
  start_route observer >"$evidence_dir/route-stale-grant.json"
  worker_git switch --detach "$old"
  wait_for 'teammate sees the detached worktree' 120 0.25 worktree_changed
  queue_feedback as_observer "$stale" "$stale_note" --route-to-worker |
    jq -e '.route_to_worker == true and .delivery.status == "pending"' >/dev/null
  wait_for 'detached checkout route invalidation' 100 0.25 route_status authorization_ended
  as_pilot feedback-route stop "$job" >"$evidence_dir/route-stopped.json"
  route_status stopped
  worker_git switch export-a

  queue_feedback as_observer "$wrong" "$wrong_note" --route-to-worker >/dev/null
  queue_feedback as_reviewer "$plain" "$plain_note" >/dev/null
  feedback_queue_flags=(--expect-epoch "$epoch")
  if [[ $feedback_routed == true ]]; then
    feedback_queue_flags+=(--route-to-worker)
  fi
  if [[ $workspace_review == 1 ]]; then
    queue_workspace_feedback
  fi
  queue_feedback as_reviewer "$feedback" "$note" "${feedback_queue_flags[@]}" >"$evidence_dir/feedback.json"
  queue_feedback as_feedback_author_without_forge "$feedback" "$note" "${feedback_queue_flags[@]}" \
    >"$evidence_dir/feedback-replay.json"
  jq -es --arg feedback "$feedback" --arg old "$old" --arg reviewer "$reviewer_id" --argjson routed "$feedback_routed" '
    length == 2 and .[0] == .[1] and (.[0] | .id == $feedback and .head_sha == $old and .author == $reviewer and
      (.route_to_worker // false) == $routed and .revision == 1 and .delivery.status == "pending")
  ' "$evidence_dir/feedback.json" "$evidence_dir/feedback-replay.json" >/dev/null
  record_queued_feedback_receipt

  previous_permission=
  action=
  if [[ $manual_feedback_recovery == 1 ]]; then
    interrupt_manual_feedback_delivery
  else
    start_route reviewer >"$evidence_dir/route-started.json"
    jq -e --arg job "$job" --arg base "$base" --arg old "$old" --arg reviewer "$reviewer_id" --argjson epoch "$epoch" '
      .job == $job and .base_sha == $base and .head_sha == $old and .epoch == $epoch and .reviewer == $reviewer
    ' "$evidence_dir/route-started.json" >/dev/null
    allow_worker_step edit
    docker exec "$owner" /fixture/out/bun -e '
      const { readdirSync, readFileSync } = await import("node:fs");
      const job = process.argv[1];
      const matches = readdirSync("/proc").filter(pid => /^\d+$/.test(pid)).filter(pid => {
        try {
          const argv = readFileSync("/proc/" + pid + "/cmdline", "utf8").split("\0");
          const command = argv.indexOf("feedback-route");
          return argv[0] === "/fixture/out/tokn-coordinator" && command > 0 &&
            argv[command + 1] === "observe" && argv[command + 2] === job;
        } catch { return false; }
      });
      if (matches.length !== 1) throw new Error("Expected one detached route for this fixture job");
      process.kill(Number(matches[0]), "SIGKILL");
    ' "$job"
    wait_for 'interrupted route' 80 0.25 route_status needs_reconcile "$feedback" "$action"
    allow_worker_step commit
    wait_transcript "$owner" "$worker" "$reply"
    check_once "$owner" "$worker" "$note"

    start_route reviewer >"$evidence_dir/route-recovery.json"
    jq -e --arg feedback "$feedback" --arg action "$action" '
      .feedback_id == $feedback and .action_id == $action
    ' "$evidence_dir/route-recovery.json" >/dev/null
    wait_for 'recovered native input receipt' 160 0.25 route_status delivered "$feedback" "$action"
    as_pilot feedback-route status "$job" >"$evidence_dir/route-delivery.json"
    printf '%s\n' 'The routed note reached one native worker once. Recovery kept the same delivery identity.'
  fi
  for excluded in "$plain_note" "$wrong_note" "$stale_note"; do
    no_native_input "$excluded" "$owner" "$worker"
  done
  for excluded in "$note" "$plain_note" "$wrong_note" "$stale_note"; do
    no_native_input "$excluded" "$owner" "$other_worker"
    no_native_input "$excluded" "$reviewer" "$recipient_worker"
    no_native_input "$excluded" "$owner" "$pilot_native"
    no_native_input "$excluded" "$reviewer" "$reviewer_native"
  done
  test "$(as_pilot job "$job" --local | jq -er .receipt.session_id)" = "$worker"

  # Retain the reviewer's task history cursor across publication and host restart.
  as_reviewer timeline export-a --after "$timeline_start" >"$evidence_dir/timeline-before-disconnect.json"
  timeline_checkpoint=$(jq -er --arg job "$job" --arg base "$base" --arg old "$old" --argjson epoch "$epoch" '
    [.events[] | select(.kind == "review_updated" and .evidence.ci == "failing")] as $failed |
    select(.history_gap == false and ($failed | length) == 1 and
      ($failed[0] | .job == $job and .epoch == $epoch and
        .evidence.base_sha == $base and .evidence.head_sha == $old)) |
    .through_revision | numbers
  ' "$evidence_dir/timeline-before-disconnect.json")
  if [[ ${transport_mode:-loopback} == ssh ]]; then
    disconnect_ssh_review_watch
  fi

  revised=$(worker_git rev-parse HEAD)
  test "$(worker_git rev-list --parents -n 1 "$revised")" = "$revised $old"
  test "$(worker_git show -s --format=%s "$revised")" = "$commit_title"
  test "$(worker_git diff-tree --no-commit-id --name-only -r "$revised")" = fixture.txt
  test "$(worker_git show "$revised:fixture.txt")" = PASS
  test -z "$(worker_git status --porcelain)"
  test "$(bare_git rev-parse "$feature_ref")" = "$old"
  test "$(bare_git rev-parse refs/heads/dev)" = "$base"
  if bare_git cat-file -e "$revised^{commit}" 2>/dev/null; then
    printf '%s\n' 'The remote already contains the unpublished worker revision.' >&2
    exit 1
  fi
  test "$(feature_updates)" = "$old"

  publish_revision --expect-head "$old" --commit "$revised" --preview >"$evidence_dir/publish-preview.json"
  jq -e --arg base "$base" --arg old "$old" --arg revised "$revised" '
    .status == "preview" and .review == "skipped" and .repository == "fixture-owner/swarm-reviews" and .number == 7 and
    .base_sha == $base and .previous_head == $old and .commit == $revised
  ' "$evidence_dir/publish-preview.json" >/dev/null
  test "$(feature_updates)" = "$old"
  test "$(receive_count)" -eq "$initial_pushes"
  worker_git remote set-url --push origin ssh://git@example.invalid/fixture-owner/swarm-reviews.git
  before_invalid_url=$(transport)
  reject invalid-push-url.log 'remote|push URL|GitHub' \
    publish_revision --expect-head "$old" --commit "$revised"
  test "$(transport)" = "$before_invalid_url"
  test "$(feature_updates)" = "$old"
  worker_git config --unset-all remote.origin.pushurl

  docker exec "$owner" sh -c 'printf "%s %s\n" "$1" "$2" >/tmp/swarm-publish-lose-ack' sh "$old" "$revised"
  if [[ $review_revalidation == 1 ]]; then
    begin_review_action_preflight "$evidence_dir/review-revalidation-selection"
  fi
  publish_revision --expect-head "$old" --commit "$revised" >"$evidence_dir/published.json"
  jq -e '.status == "published" and .review == "observed"' "$evidence_dir/published.json" >/dev/null
  if [[ $review_revalidation == 1 ]]; then
    verify_changed_review_preflight "$evidence_dir/review-revalidation-selection"
  fi
  test "$(receive_count)" -eq "$((initial_pushes + 1))"
  test "$(bare_git rev-parse "$feature_ref")" = "$revised"
  test "$(bare_git show "$revised:fixture.txt")" = PASS
  test "$(bare_git rev-parse refs/heads/dev)" = "$base"
  test "$(feature_updates)" = "$(printf '%s\n%s' "$revised" "$old")"
  transport >"$evidence_dir/transport.log"
  grep -Fxq "receipt-lost $old $revised" "$evidence_dir/transport.log"
  review_attention as_observer open_review "$revised" passing

  publish_revision --expect-head "$old" --commit "$revised" >"$evidence_dir/publish-replay.json"
  jq -e '.status == "already_published" and .review == "observed"' "$evidence_dir/publish-replay.json" >/dev/null
  test "$(feature_updates)" = "$(printf '%s\n%s' "$revised" "$old")"
  test "$(receive_count)" -eq "$((initial_pushes + 1))"

  if [[ ${transport_mode:-loopback} == ssh ]]; then
    # The reviewer is offline here. The observer reads the shared history over its own forward.
    record_review_history before-restart observer
  fi
  stop_project
  serve
  if [[ ${transport_mode:-loopback} == ssh ]]; then
    resume_ssh_review_watch
    record_review_history after-restart reviewer
    for suffix in '' -diff; do
      jq -es '.[0] == .[1]' "$evidence_dir/review-history-before-restart$suffix.json" \
        "$evidence_dir/review-history-after-restart$suffix.json" >/dev/null
    done
    printf '%s\n' 'The reviewer recovered the same failing epoch and exact old diff after the SSH project restart.'
  fi
  verify_advanced_inline_review_comments
  if [[ $manual_feedback_recovery == 1 ]]; then
    recover_historical_manual_feedback
  fi
  record_shared_ci passing-after-restart "$revised" passing
  as_reviewer timeline export-a --after "$timeline_checkpoint" >"$evidence_dir/timeline-resumed.json"
  jq -e --arg job "$job" --arg base "$base" --arg head "$revised" --argjson epoch "$epoch" \
    --argjson checkpoint "$timeline_checkpoint" '
    .through_revision as $latest |
    .task == "export-a" and .history_gap == false and .available_after <= $checkpoint and $latest > $checkpoint and
    all(.events[]; .task == "export-a" and .revision > $checkpoint and .revision <= $latest) and
    ([.events[] | select(.kind == "review_updated" and .evidence != null)] |
      length == 1 and (.[0] | .job == $job and .repository == "fixture-owner/swarm-reviews" and .number == 7 and
        .epoch == ($epoch + 1) and .evidence.base_sha == $base and .evidence.head_sha == $head and .evidence.ci == "passing"))
  ' "$evidence_dir/timeline-resumed.json" >/dev/null

  as_reviewer timeline export-a --after "$timeline_start" >"$evidence_dir/timeline-recovered.json"
  jq -es --arg job "$job" --arg base "$base" --arg old "$old" --arg head "$revised" \
    --argjson epoch "$epoch" --argjson start "$timeline_start" '
    .[0] as $before | .[1] |
    .through_revision as $latest |
    .project_id == $before.project_id and .task == "export-a" and .history_gap == false and .available_after <= $start and
    all(.events[]; .task == "export-a" and .revision > $start and .revision <= $latest) and
    ([.events[].revision] | . == unique) and
    any(.events[]; .kind == "job_observed" and .job == $job and .observation.worktree == "changed") and
    any(.events[]; .kind == "job_observed" and .job == $job and .observation.needs_input) and
    ([.events[] | select(.kind == "review_updated" and .evidence != null)] |
      length == 2 and
      all(.[]; .job == $job and .repository == "fixture-owner/swarm-reviews" and .number == 7 and .evidence.base_sha == $base) and
      (.[0] | .epoch == $epoch and .evidence.head_sha == $old and .evidence.ci == "failing") and
      (.[1] | .epoch == ($epoch + 1) and .evidence.head_sha == $head and .evidence.ci == "passing"))
  ' "$evidence_dir/timeline-before-review.json" "$evidence_dir/timeline-recovered.json" >/dev/null

  timeline_latest=$(jq -er '.through_revision | numbers' "$evidence_dir/timeline-recovered.json")
  as_reviewer timeline export-a --after "$timeline_latest" >"$evidence_dir/timeline-current.json"
  jq -e '.task == "export-a" and .history_gap == false and .events == []' "$evidence_dir/timeline-current.json" >/dev/null
  as_reviewer timeline export-b >"$evidence_dir/timeline-sibling.json"
  jq -e --arg job "$job" --arg other "$other_job" --arg verified "$verified_job" '
    .task == "export-b" and all(.events[]; .task == "export-b" and .job != $job) and
      any(.events[]; .kind == "job_admitted" and .job == $other) and
      any(.events[]; .kind == "job_admitted" and .job == $verified)
  ' "$evidence_dir/timeline-sibling.json" >/dev/null
  for excluded in /fixture/workspaces/ /fixture/reviewer-private/ "$worker" "$other_worker" "$recipient_worker" \
    "$pilot_native" "$reviewer_native" SWARM_HANDOFF_ DOCKER_HANDOFF_ \
    "$previous_permission" "$reply" "$note" "$plain_note" "$wrong_note" "$stale_note" \
    DOCKER_WORKER_A_DONE DOCKER_WORKER_B_DONE SWARM_REVIEW_ARTIFACT_EXPECTED_BODY SWARM_REVIEW_ARTIFACT_DECISION_REASON \
    "$(jq -r '.receipt.session_key // empty' "$evidence_dir/native-attention.json")" \
    "$(jq -r '.receipt.request_id // empty' "$evidence_dir/native-attention.json")" \
    "$(jq -er .receipt.session_key "$evidence_dir/recipient-handoff-worker.json")" \
    "$(jq -er .receipt.request_id "$evidence_dir/recipient-handoff-worker.json")" \
    "$(jq -er .interaction_id "$evidence_dir/recipient-handoff-permission.json")" \
    "$(jq -er .peer <<<"$verification_proof")" \
    "$(jq -r '.attention.instance_id // empty' "$evidence_dir/native-attention.json")"; do
    if [[ -n "$excluded" ]] && grep -Fq -- "$excluded" "$evidence_dir"/timeline-*.json; then
      printf '%s\n' 'Shared task timeline exposed private native information.' >&2
      exit 1
    fi
  done
  printf '%s\n' 'The disconnected reviewer recovered both exact CI transitions after the host restart.'

  reject stale-approval.log 'head|commit|revision' as_reviewer review-action "$job" \
    --expect-base "$base" --expect-head "$old" --event approve
  printf '%s\n' 'One remote update was confirmed despite a lost receipt. Replay left the remote unchanged.'

  # Advance the disposable remote during receive-pack. Its competing tip is
  # itself an ancestor of the candidate, so ordinary fast-forward rules would allow it.
  docker exec "$owner" sh -c '
    set -eu
    git -C "$1" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm competitor --allow-empty
    git -C "$1" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm candidate --allow-empty
  ' sh "$checkout"
  candidate=$(worker_git rev-parse HEAD)
  competing=$(worker_git rev-parse HEAD^)
  test "$(worker_git rev-parse HEAD^^)" = "$revised"
  worker_git merge-base --is-ancestor "$competing" "$candidate"
  worker_git push -q "$bare_path" "$competing:refs/fixture/competitor"
  docker exec "$owner" sh -c 'printf "%s %s\n" "$1" "$2" >/tmp/swarm-publish-race' sh "$revised" "$competing"
  reject stale-lease.log 'head moved|branch update|publication' \
    publish_revision --expect-head "$revised" --commit "$candidate"
  test "$(receive_count)" -eq "$((initial_pushes + 2))"
  test "$(feature_updates)" = "$(printf '%s\n%s\n%s' "$competing" "$revised" "$old")"
  transport >"$evidence_dir/transport.log"
  grep -Fxq "competing $revised $competing" "$evidence_dir/transport.log"
  reject visible-competitor.log 'head changed|heads do not match' \
    publish_revision --expect-head "$revised" --commit "$candidate"
  test "$(receive_count)" -eq "$((initial_pushes + 2))"
  test "$(bare_git rev-parse "$feature_ref")" = "$competing"
  feature_updates >"$evidence_dir/feature-reflog.txt"
  bare_git update-ref -m 'fixture restored reviewed tip' "$feature_ref" "$revised" "$competing"
  worker_git reset --hard "$revised" >/dev/null

  reject stale-review.log 'head changed' as_reviewer review "$job" --expect-base "$base" --expect-head "$old" --diff
  as_reviewer review "$job" --expect-base "$base" --expect-head "$revised" --diff >"$evidence_dir/passing-review.json"
  jq -e --arg old "$old" --arg revised "$revised" --arg feedback "$feedback" --arg action "$action" \
    --arg plain "$plain" --arg wrong "$wrong" --argjson epoch "$epoch" '
    .shared.evidence.ci == "passing" and .snapshot.checks.head_sha == $revised and
    .shared.epoch == $epoch + 1 and (.snapshot.diff | contains("+PASS")) and
    any(.shared.feedback[]; .id == $feedback and .epoch == $epoch and .head_sha == $old and
      .delivery.status == "delivered" and .delivery.action_id == $action) and
    any(.shared.feedback[]; .id == $plain and .delivery.status == "pending" and .route_to_worker != true) and
    any(.shared.feedback[]; .id == $wrong and .delivery.status == "pending" and .route_to_worker == true) and
    ([.shared.feedback[] | select(.delivery.status == "delivered")] | length) == 1
  ' "$evidence_dir/passing-review.json" >/dev/null
  if [[ $pinned_review_handoff == 1 ]]; then
    advance_pinned_review_handoff
  fi
  if [[ $ci_inspection == 1 ]]; then
    verify_historical_ci_inspection
  fi
  verify_historical_feedback_receipt
  if [[ $workspace_review == 1 ]]; then
    verify_workspace_revised_review
  fi
  model_counts | jq -e --arg old "$old" '
    .review.heads == [$old] and .review.write_calls == 1 and .review.commit_calls == 1 and .review.replies >= 1
  ' >/dev/null
  passing_shared_review=$(as_shared_observer job "$job" | jq -cS .review)
  release_review_action "$historical_review"
  if [[ $reported_review_decisions == 1 ]]; then
    share_historical_review_decision
  fi
  recover_review_action "$historical_review" "$old" "$historical_review_event" "$historical_review_note" true
  test "$(as_shared_observer job "$job" | jq -cS .review)" = "$passing_shared_review"

  source "$scenario_dir/watcher-recovery.sh"
  exercise_watcher_recovery
  approval_review="$evidence_dir/review-action-approval"
  if [[ $workspace_review_actions == 1 ]]; then
    verify_workspace_approval "$approval_review"
  else
    begin_lost_review_action "$approval_review" "$revised" approve "$approval_review_note"
    release_review_action "$approval_review"
    reject_review_action_mismatches "$approval_review"
    recover_review_action "$approval_review" "$revised" approve "$approval_review_note" false
  fi
  as_reviewer review-action-status "$job" >"$evidence_dir/review-action-list.json"
  jq -es '
    (.[0] | sort_by(.request_id)) == ([.[1], .[2]] | map(.historical = null) | sort_by(.request_id))
  ' "$evidence_dir/review-action-list.json" "$historical_review-status.json" "$approval_review-status.json" >/dev/null
  if [[ $reported_review_decisions == 1 ]]; then
    share_current_review_decision
  fi
  forge_json audit >"$evidence_dir/review-action-recovered-audit.json"
  verify_review_action_forge_audit "$evidence_dir/review-action-recovered-audit.json"
  verify_shared_review_action_privacy
  printf '%s\n' 'The reviewer recovered both lost review responses. GitHub received each review once, on its exact commit.'
  if [[ $verified_integration_close == 1 ]]; then
    reject_open_task_integration
  fi
  if [[ $merge_status_check == 1 ]]; then
    verify_open_merge_status
  fi
  selected_merge=(merge "$job" --expect-base "$base" --expect-head "$revised")
  if [[ $merge_revalidation == 1 ]]; then
    verify_revoked_merge_preflight
  fi
  merge_puts=1
  case $merge_case in
    base_moved)
      expect_unverified_squash merge-base-moved
      forge_json audit >"$evidence_dir/merge-base-moved-audit.json"
      moved_base=$(jq -er '.moved_base' "$evidence_dir/merge-base-moved-audit.json")
      merged=$(jq -er '.merge.sha' "$evidence_dir/merge-base-moved-audit.json")
      test "$moved_base" != "$base"
      test "$(bare_git rev-list --parents -n 1 "$moved_base")" = "$moved_base $base"
      verify_squash "$moved_base" "$merged"
      verify_merge_requests "$evidence_dir/merge-base-moved-audit.json" "$moved_base" "$merged" '[200]'
      expect_unverified_squash merge-base-moved-retry
      for attempt in merge-base-moved merge-base-moved-retry; do
        grep -Fq -- "$merged" "$evidence_dir/$attempt.log"
        grep -Fq -- "$moved_base" "$evidence_dir/$attempt.log"
      done
      if [[ $verified_integration_close == 1 ]]; then
        reject_wrong_integration_parent
      fi
      if [[ $merge_status_check == 1 ]]; then
        verify_wrong_parent_merge_status
      fi
      forge_json audit >"$evidence_dir/forge-audit.json"
      jq -es '
        length == 2 and .[0].writes == .[1].writes and .[0].merge == .[1].merge
      ' "$evidence_dir/merge-base-moved-audit.json" "$evidence_dir/forge-audit.json" >/dev/null
      printf '%s\n' 'The remote squash used the intervening dev commit. Swarm rejected the selected base and sent no second merge request.'
      return 0
      ;;
    readback_failure)
      expect_unverified_squash merge-readback-failure
      forge_json audit >"$evidence_dir/merge-readback-failure-audit.json"
      merged=$(jq -er '.merge.sha' "$evidence_dir/merge-readback-failure-audit.json")
      grep -Fq -- "$merged" "$evidence_dir/merge-readback-failure.log"
      verify_squash "$base" "$merged"
      verify_merge_requests "$evidence_dir/merge-readback-failure-audit.json" "$base" "$merged" '[503]'
      merge_read_statuses='[503,200]'
      if [[ $merge_status_check == 1 ]]; then
        verify_interrupted_merge_status merge-status-readback reported_merged
        merge_read_statuses='[503,200,200]'
      fi
      ;;
    poll_failure)
      merge_read_statuses='[200]'
      if [[ $workspace_review_actions == 1 ]]; then
        verify_workspace_squash
      elif [[ $merge_revalidation == 1 ]]; then
        exercise_pending_merge_revalidation
      else
        expect_unverified_squash merge-poll-failure
        forge_json audit >"$evidence_dir/merge-poll-failure-audit.json"
        merged=$(jq -er '.merge.sha' "$evidence_dir/merge-poll-failure-audit.json")
        merge_request_id=$(jq -er '
          .merge_admission as $uuid | select(($uuid | test("^[a-f0-9-]{36}$")) and
            .merge_polls == [{actor:"reviewer", uuid:$uuid, status:503}]) | $uuid
        ' "$evidence_dir/merge-poll-failure-audit.json")
        grep -Fq -- "$merge_request_id" "$evidence_dir/merge-poll-failure.log"
        verify_squash "$base" "$merged"
        verify_merge_requests "$evidence_dir/merge-poll-failure-audit.json" "$base" "$merged" '[]'
        if [[ $merge_status_check == 1 ]]; then
          verify_interrupted_merge_status merge-status-lost-poll pending
          merge_read_statuses='[200,200]'
        fi
      fi
      ;;
    blocked_ci)
      exercise_required_check
      merge_read_statuses='[200]'
      merge_puts=2
      ;;
    exact)
      merge_read_statuses='[200]'
      ;;
  esac
  local merged_ci=unknown
  if [[ $workspace_review_actions == 1 ]]; then
    # The passive Viewer check leaves shared progress alone. Sample the merged PR in the normal project review flow.
    as_reviewer review "$job" --expect-head "$revised" >"$evidence_dir/workspace-squash-shared-refresh.json"
    merged_ci=passing
  else
    as_reviewer "${selected_merge[@]}" >"$evidence_dir/merge.json"
  fi
  merged=$(jq -er --arg base "$base" --arg head "$revised" '
    select(.reviewed_base == $base and .reviewed_head == $head and .merge_parent == $base and .outcome == "squashed"
      and (.shared_review_published | type == "boolean")) |
    .merge_commit | select(test("^[a-f0-9]{40}$"))
  ' "$evidence_dir/merge.json")
  verify_squash "$base" "$merged"
  if [[ ${transport_mode:-loopback} == ssh ]]; then
    verify_ssh_review_squash
  fi
  forge_json audit >"$evidence_dir/merge-verification-audit.json"
  if [[ $workspace_review_actions == 0 ]]; then
    verify_merge_requests "$evidence_dir/merge-verification-audit.json" "$base" "$merged" "$merge_read_statuses" "$merge_puts"
  fi
  as_reviewer job "$job" >"$evidence_dir/merge-verified-shared.json"
  jq -e --arg head "$revised" --arg merge "$merged" --arg ci "$merged_ci" '
    .review.evidence | .merged and (.open | not) and
      .base_sha == $merge and .head_sha == $head and .merge_commit == $merge and .ci == $ci
  ' "$evidence_dir/merge-verified-shared.json" >/dev/null
  if [[ $merge_case == readback_failure ]]; then
    printf '%s\n' 'After Git data recovered, the same merge command verified the original squash without sending another request.'
  fi
  if [[ $merge_case == poll_failure && $workspace_review_actions == 0 ]]; then
    jq -e --arg uuid "$merge_request_id" --argjson status_check "$((merge_status_check && ! merge_revalidation))" '
      .merge_admission == $uuid and .merge_polls ==
        ([{actor:"reviewer", uuid:$uuid, status:503}, {actor:"reviewer", uuid:$uuid, status:200}] +
          (if $status_check == 1 then [{actor:"reviewer", uuid:$uuid, status:200}] else [] end))
    ' "$evidence_dir/merge-verification-audit.json" >/dev/null
    printf '%s\n' 'After the merge status outage, the same command polled the original admission and verified the squash.'
    if [[ $merge_revalidation == 1 ]]; then
      verify_alternate_account_existing_merge
    fi
  fi
  if [[ $merge_case == blocked_ci ]]; then
    jq -es --arg base "$base" --arg head "$revised" '
      .[0] as $denied | .[1] as $success |
      $denied.merge_admission as $first | $success.merge_admission as $retry |
      ($retry | test("^[a-f0-9-]{36}$")) and $first != $retry and
      $success.approval == $denied.approval and
      $success.merge_attempts == [$denied.merge_attempts[0], {actor:"reviewer",uuid:$retry,head:$head,base:$base,status:202}] and
      $success.merge_polls == [$denied.merge_polls[0], {actor:"reviewer",uuid:$retry,status:200,decision:"merged"}]
    ' "$evidence_dir/merge-required-check-audit.json" "$evidence_dir/merge-verification-audit.json" >/dev/null
    bare_git reflog show --format=%H refs/heads/dev >"$evidence_dir/merge-required-check-dev-after.txt"
    {
      printf '%s\n' "$merged"
      cat "$evidence_dir/merge-required-check-dev-before.txt"
    } | cmp - "$evidence_dir/merge-required-check-dev-after.txt"
    printf '%s\n' 'The required check blocked the first merge. After it passed on the same head, the reviewer retried and dev advanced once.'
  fi
  as_reviewer review "$job" --expect-head "$revised" |
    jq -e '.shared.evidence.merged and (.shared.evidence.open | not)' >/dev/null
  if [[ $merge_status_check == 1 ]]; then
    verify_independent_merge_status
  fi

  if [[ $verified_integration_close == 1 ]]; then
    complete_verified_integration
  else
    as_pilot complete export-a --note 'Verified exact review and integration.' >/dev/null
  fi
  cleanup_ready() {
    as_pilot worktree "$job" >"$evidence_dir/merged-worktree.json" &&
      jq -e '.status == "safe_to_clean_up"' "$evidence_dir/merged-worktree.json" >/dev/null
  }
  wait_for 'integrated worktree cleanup eligibility' 80 0.25 cleanup_ready
  jq -e --arg job "$job" --arg path "$checkout" --arg revised "$revised" --arg merged "$merged" '
    .job == $job and .task == "export-a" and .status == "safe_to_clean_up" and
    .checkout.worktree == $path and .checkout.branch == "export-a" and
    .checkout.base_ref == "refs/heads/dev" and .checkout.head == $revised and .checkout.base_head == $merged
  ' "$evidence_dir/merged-worktree.json" >/dev/null
  as_reviewer job "$job" >"$evidence_dir/merged-job.json"
  jq -e --arg job "$job" --arg revised "$revised" --arg merged "$merged" '
    .id == $job and .task == "export-a" and .target.repository == "fixture-owner/swarm-reviews" and
    .observation.has_session and .review.link.number == 7 and
    .review.evidence.head_sha == $revised and .review.evidence.merge_commit == $merged
  ' "$evidence_dir/merged-job.json" >/dev/null
  record_merged_task_views
  as_reviewer artifact show "$verification_artifact" | jq -e --arg id "$verification_artifact" \
    --arg body "$verification_body" '
    .id == $id and .task == "export-a" and (.body | rtrimstr("\n")) == $body
  ' >/dev/null
  verify_watcher_recovery_lifecycle
  verify_revoked_inline_review_comments
  wait_for 'the revoked member peer route to end' 80 0.25 peer_route_revocation_seen
  forge_json audit >"$evidence_dir/forge-audit.json"
  verify_review_action_forge_audit "$evidence_dir/forge-audit.json"
  jq -e --arg old "$old" --arg revised "$revised" --arg base "$base" --arg merged "$merged" --argjson merge_puts "$merge_puts" '
    any(.checks[]; .head_sha == $old and .conclusion == "failure") and
    any(.checks[]; .head_sha == $revised and .conclusion == "success") and
    .approval.actor == "reviewer" and .approval.commit_id == $revised and
    .merge == {sha:$merged,base:$base,head:$revised,actor:"reviewer"} and
    ([.writes[] | [.actor,.method,.endpoint]] == [
      ["observer","POST","repos/fixture-owner/swarm-reviews/pulls"],
      ["pilot","POST","repos/fixture-owner/swarm-reviews/pulls"],
      ["reviewer","POST","repos/fixture-owner/swarm-reviews/pulls/7/reviews"],
      ["reviewer","POST","repos/fixture-owner/swarm-reviews/pulls/7/reviews"]] +
      [range($merge_puts) | ["reviewer","PUT","repos/fixture-owner/swarm-reviews/pulls/7/merge-async"]])
  ' "$evidence_dir/forge-audit.json" >/dev/null
  printf 'The reviewer merged %s as %s. Both clients retained the job and review links.\n' "$revised" "$merged"
)
