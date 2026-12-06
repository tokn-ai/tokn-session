# Sourced inside the Grok review fixture, with its project and forge helpers available.

watcher_processes() {
  local client=$1 kind=$2 mode=${3:-list} reference=${4:-$job}
  docker exec "$client" /fixture/out/bun -e '
    const fs = require("node:fs");
    const [kind, reference, mode] = process.argv.slice(1);
    const processes = fs.readdirSync("/proc").filter((pid) => /^\d+$/.test(pid)).flatMap((pid) => {
      try {
        const args = fs.readFileSync(`/proc/${pid}/cmdline`, "utf8").split("\0").slice(0, -1);
        if (args[0] !== "/fixture/out/tokn-coordinator") return [];
        const workspace_observer = kind === "worker" && args.length === 7 && args[1] === "--swarm-job-observer" &&
          args[2] === "/tmp/swarm-profile/.tokn-swarm-profile/credential.json" && args[3] === "7668" &&
          ["/tmp/swarm-service", "/tmp/swarm-service/"].includes(args[4]) && /^[a-f0-9]{64}$/.test(args[5]) && args[6] === reference;
        const cli_watcher = args.includes("project") && args.includes("/tmp/swarm-profile");
        const match = workspace_observer || (cli_watcher && (kind === "task"
          ? args.at(-3) === "task" && args.at(-2) === reference && args.at(-1) === "--watch"
          : kind === "ci"
            ? args.at(-4) === "ci" && args.at(-3) === "observe" && args.at(-2) === reference
            : args.at(-2) === "observe" && args.at(-1) === reference));
        if (!match) return [];
        const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
        const fields = stat.slice(stat.lastIndexOf(") ") + 2).split(" ");
        if (["Z", "X", "x"].includes(fields[0])) return [];
        return [{ pid: Number(pid), start_ticks: fields[19] }];
      } catch (error) {
        if (error.code === "ENOENT" || error.code === "ESRCH") return [];
        throw error;
      }
    });
    if (mode === "kill" || mode === "terminate") {
      if (processes.length !== 1) throw new Error(`Expected exactly one ${kind} process before stopping it`);
      process.kill(processes[0].pid, mode === "kill" ? "SIGKILL" : "SIGTERM");
    }
    console.log(JSON.stringify(processes));
  ' "$kind" "$reference" "$mode"
}

watcher_count() {
  watcher_processes "$1" "$2" list "${4:-$job}" | jq -e --argjson count "$3" 'length == $count' >/dev/null
}

watcher_ci_sampled() {
  "$1" ci status "$job" | jq -e '
    .status == "watching" and (.last_success_at | type == "number")
  ' >/dev/null
}

watcher_worktree_is() {
  as_reviewer job "$job" | jq -e --arg state "$1" \
    '.observation.worktree == $state and .observation.has_session' >/dev/null
}

watcher_race() {
  local actor=$1 key=$2 first second other_key=job_observers
  if [[ $key == job_observers ]]; then other_key=ci_watchers; fi
  "$actor" recover-watchers >"$evidence_dir/recover-$key-a.json" </dev/null &
  first=$!
  "$actor" recover-watchers >"$evidence_dir/recover-$key-b.json" </dev/null &
  second=$!
  wait "$first"
  wait "$second"
  jq -es --arg key "$key" --arg other_key "$other_key" --arg job "$job" '
    length == 2 and all(.[]; [.[$key][] | select(.job == $job)] | length == 1) and
    all(.[]; all(.[$other_key][]; .job != $job)) and
    ([.[] | .[$key][] | select(.job == $job) | .disposition] | sort) == ["already_running", "restored"]
  ' "$evidence_dir/recover-$key-a.json" "$evidence_dir/recover-$key-b.json" >/dev/null
}

verify_observer_outage() {
  local prefix=$1 original_job=$2 read_status=$3
  wait_for 'the reviewer task watch starts with a fresh report' 80 0.25 \
    private_watch_event "$prefix-task-watch.jsonl" '
      .task.id == "export-a" and ((.stale_job_reports // []) | index($job)) == null
    ' --arg job "$job"
  wait_for 'the same task watch flags the report from the stopped observer' 75 1 \
    private_watch_event "$prefix-task-watch.jsonl" '
      .task.id == "export-a" and ((.stale_job_reports // []) | index($job)) != null and
      any(.attention.items[]; .kind == "job_report_stale" and .job.job_id == $job)
    ' --arg job "$job"
  "$read_status" status >"$prefix-stale-project.json"
  as_reviewer task export-a >"$prefix-stale-task.json"
  as_reviewer job "$job" >"$prefix-stale-job.json"
  as_pilot attention >"$prefix-stale-owner-attention.json"
  as_pilot job "$job" --local | jq -e --arg worker "$worker" '
    .receipt.session_id == $worker and .receipt.session_key != null and .live.session_key == .receipt.session_key
  ' >/dev/null
  jq -e --arg job "$job" '(.stale_job_reports // []) | index($job) != null' "$prefix-stale-project.json" >/dev/null
  jq -es --arg job "$job" '
    .[0] as $before | .[1] as $stale |
    $stale.revision > $before.revision and $stale.board_revision == $before.board_revision and
    $stale.task == $before.task and $stale.stale_job_reports == [$job]
  ' "$prefix-before-task.json" "$prefix-stale-task.json" >/dev/null
  jq -es '
    .[1].report_stale == true and
    (map({id, task, owner, provider, target, revision, observed_at, observation}) | .[0] == .[1]) and
    (.[0].observation | .has_session and .worktree == "clean" and (.status == "idle" or .status == "running"))
  ' "$original_job" "$prefix-stale-job.json" >/dev/null
  verify_outage_attention "$prefix-stale-owner-attention.json" "$job" export-a "$pilot_id" job_report_stale true
  verify_outage_attention "$prefix-stale-task.json" "$job" export-a "$pilot_id" job_report_stale false
}

recovered_worker_report() {
  local output=$1 stale_job=$2
  as_reviewer job "$job" >"$output" && jq -e --slurpfile stale "$stale_job" --arg job "$job" '
    $stale[0] as $before |
    .id == $job and $before.id == $job and $before.report_stale == true and (.report_stale | not) and
    .revision > $before.revision and .observed_at > $before.observed_at and .observation == $before.observation
  ' "$output" >/dev/null
}

verify_observer_outage_timeline() {
  local prefix=$1 cursor=$2 stale_task=$3 fresh_job=$4 after output
  wait_for 'the SSH observer replays both worker report transitions' 20 0.25 \
    read_observer_timeline "$prefix-replay.json" export-a --after "$cursor"
  verify_observer_timeline_window "$prefix-replay.json" "$prefix-before.json" export-a "$cursor"
  jq -e --slurpfile stale "$stale_task" --slurpfile fresh "$fresh_job" --arg job "$job" --arg pilot "$pilot_id" '
    [.events[] | select(.kind == "job_reports_stale" or .kind == "job_report_recovered")] as $transitions |
    $stale[0].stale_job_reports == [$job] and $fresh[0].id == $job and ($fresh[0].report_stale | not) and
    ($transitions |
      length == 2 and (.[0] | .kind == "job_reports_stale" and .jobs == [$job] and
        has("reported_by") and .reported_by == null and .revision <= $stale[0].revision) and
      (.[1] | .kind == "job_report_recovered" and .job == $job and .reported_by == $pilot and
        .revision > $stale[0].revision and .observation == null)) and
    any(.events[]; .kind == "job_observed" and .job == $job and
      .revision > $transitions[1].revision and .observation.worktree == "dirty")
  ' "$prefix-replay.json" >/dev/null
  after=$(jq -er '.through_revision' "$prefix-replay.json")
  wait_for 'the SSH observer continues from the worker report cursor' 20 0.25 \
    read_observer_timeline "$prefix-current.json" export-a --after "$after"
  verify_observer_timeline_window "$prefix-current.json" "$prefix-before.json" export-a "$after"
  wait_for 'the SSH observer reads the sibling worker timeline' 20 0.25 \
    read_observer_timeline "$prefix-sibling.json" export-b --after "$cursor"
  verify_observer_timeline_window "$prefix-sibling.json" "$prefix-before.json" export-b "$cursor"
  jq -e 'all(.events[]; .kind != "job_reports_stale" and .kind != "job_report_recovered")' "$prefix-current.json" >/dev/null
  jq -e --arg job "$job" 'all(.events[]; .job != $job and ((.jobs // []) | index($job)) == null)' \
    "$prefix-sibling.json" >/dev/null
  verify_shared_timeline_redaction "$prefix-replay.json" "$prefix-current.json" "$prefix-sibling.json"
  for output in "$prefix-replay.json" "$prefix-current.json" "$prefix-sibling.json"; do
    verify_task_view_redaction "$output"
  done
  printf '%s\n' 'The SSH observer replayed host expiry, recovery on an unchanged heartbeat, and the later dirty worktree report.'
}

verify_observer_report_resumed() {
  local prefix=$1 current_job=$2 watch_pid=$3 stale_revision watch_status=0
  stale_revision=$(jq -er .revision "$prefix-stale-task.json")
  wait_for 'the same task watch clears the stale report after the worker reports again' 80 0.25 \
    private_watch_event "$prefix-task-watch.jsonl" '
      .revision > $stale and ((.stale_job_reports // []) | index($job)) == null and
      any(.jobs[]; .id == $job and .observation.worktree == "dirty") and
      all(.attention.items[]; .kind != "job_report_stale" or .job.job_id != $job)
    ' --arg job "$job" --argjson stale "$stale_revision"
  watcher_processes "$reviewer" task terminate export-a >/dev/null
  wait "$watch_pid" || watch_status=$?
  test "$watch_status" -eq 0 || test "$watch_status" -eq 143
  as_shared_observer status >"$prefix-cleared-project.json"
  as_reviewer task export-a >"$prefix-cleared-task.json"
  as_pilot attention >"$prefix-cleared-owner-attention.json"
  jq -e --arg job "$job" '(.stale_job_reports // []) | index($job) == null' "$prefix-cleared-project.json" >/dev/null
  jq -es '
    .[0] as $stale | .[1] as $fresh |
    ($fresh.report_stale // false) == false and $fresh.revision > $stale.revision and
    $fresh.observed_at > $stale.observed_at and
    (map({id, task, owner, provider, target}) | .[0] == .[1])
  ' "$prefix-stale-job.json" "$current_job" >/dev/null
  jq -es --arg member "$reviewer_id" --argjson stale "$stale_revision" '
    .[0].board_revision as $board |
    all(.[]; .task.id == "export-a" and .member_id == $member and .board_revision == $board) and
    (map(.revision) | . == (unique | sort)) and any(.[]; .revision >= $stale)
  ' "$prefix-task-watch.jsonl" >/dev/null
  verify_outage_attention "$prefix-cleared-owner-attention.json" "$job" export-a "$pilot_id" '' true
  verify_outage_attention "$prefix-cleared-task.json" "$job" export-a "$pilot_id" '' false
  verify_task_view_redaction "$prefix-task-watch.jsonl"
  printf '%s\n' 'The reviewer kept the last worker observation during the observer outage and saw the same task watch clear the stale report after recovery.'
}

exercise_watcher_recovery() {
  local kind read_offset before_publishes original_receipt marker="$checkout/.fixture-recover-marker"
  local audited_before="$evidence_dir/recover-forge-before.json" audited_after="$evidence_dir/recover-forge-after.json"
  local model_before="$evidence_dir/recover-model-before.json" model_after="$evidence_dir/recover-model-after.json"
  local shared_before="$evidence_dir/recover-shared-before.json" shared_after="$evidence_dir/recover-shared-after.json"
  local task_watch_pid prefix="$evidence_dir/observer-outage"
  local timeline="$evidence_dir/ssh-worker-report-timeline" cursor= stale_status_reader=as_shared_observer

  as_reviewer ci start "$job" >"$evidence_dir/recover-stopped-start.json"
  wait_for 'the reviewer CI watcher samples' 80 0.25 watcher_ci_sampled as_reviewer
  as_reviewer ci stop "$job" | jq -e '.status == "stopped"' >/dev/null
  wait_for 'the explicitly stopped CI process exits' 80 0.25 watcher_count "$reviewer" ci 0
  as_observer ci start "$job" >"$evidence_dir/recover-ci-start.json"
  wait_for 'the observer CI watcher samples' 80 0.25 watcher_ci_sampled as_observer
  wait_for 'the shared admitted checkout is clean' 80 0.25 watcher_worktree_is clean
  original_receipt=$(as_pilot job "$job" --local | jq -ce '.receipt | {session_id, session_key, request_id}')
  jq -e --arg worker "$worker" '
    .session_id == $worker and ([.session_key, .request_id] | all(type == "string" and length > 0))
  ' <<<"$original_receipt" >/dev/null

  watcher_processes "$observer" ci kill >"$evidence_dir/recover-ci-dead.json" || fail 'Could not stop the original CI watcher.'
  wait_for 'the original CI watcher exits' 80 0.25 watcher_count "$observer" ci 0
  as_observer ci status "$job" >"$evidence_dir/recover-ci-inactive.json"
  jq -e '.status == "inactive"' "$evidence_dir/recover-ci-inactive.json" >/dev/null
  if [[ $observer_outage == 1 && $transport_mode == ssh ]]; then
    source "$scenario_dir/timeline-replay.sh"
    cursor=$(capture_observer_timeline_cursor "$timeline" export-a)
    disconnect_observer_timeline "$timeline" export-a "$cursor"
    stale_status_reader=as_reviewer
  fi
  watcher_processes "$owner" worker kill >"$evidence_dir/recover-worker-dead.json" || fail 'Could not stop the original job observer.'
  wait_for 'the original job observer exits' 80 0.25 watcher_count "$owner" worker 0

  docker exec "$owner" sh -eu -c '
    test ! -e "$1"
    if [ -z "$3" ]; then : >"$1"; fi
    printf "%s\n" "$2" >/tmp/swarm-recovery-failing-sha
  ' sh "$marker" "$revised" "$cursor"
  watcher_worktree_is clean
  review_attention as_reviewer open_review "$revised" passing
  as_reviewer job "$job" >"$shared_before"
  before_publishes=$(receive_count)
  forge_json audit >"$audited_before"
  model_counts >"$model_before"
  read_offset=$(jq -er '.reads | length' "$audited_before")

  if [[ $observer_outage == 1 ]]; then
    source "$scenario_dir/outage-attention.sh"
    as_reviewer task export-a >"$prefix-before-task.json"
    SWARM_FIXTURE_PROJECT_TIMEOUT=120 as_reviewer task export-a --watch </dev/null \
      >"$prefix-task-watch.jsonl" 2>"$prefix-task-watch.log" &
    task_watch_pid=$!
    verify_observer_outage "$prefix" "$shared_before" "$stale_status_reader"
  fi

  watcher_race as_pilot job_observers
  if [[ -n $cursor ]]; then
    wait_for 'the original runner sends an unchanged heartbeat while the SSH observer is disconnected' 80 0.25 \
      recovered_worker_report "$timeline-fresh-job.json" "$prefix-stale-job.json"
    docker exec "$owner" sh -eu -c 'test ! -e "$1"; : >"$1"' sh "$marker"
    start_swarm_ssh_tunnel "$observer" project
  fi
  watcher_race as_observer ci_watchers
  as_reviewer recover-watchers >"$evidence_dir/recover-stopped.json"
  jq -e --arg job "$job" '
    any(.ci_watchers[]; .job == $job and .disposition == "stopped")
  ' "$evidence_dir/recover-stopped.json" >/dev/null
  watcher_count "$reviewer" ci 0
  wait_for 'the restored job observer reports the dirty worktree' 80 0.25 watcher_worktree_is dirty
  wait_for 'the restored watcher shares failed CI on the same exact head' 80 0.25 \
    review_attention as_reviewer ci_failing "$revised" failing
  as_reviewer job "$job" >"$shared_after"
  if [[ $observer_outage == 1 ]]; then
    verify_observer_report_resumed "$prefix" "$shared_after" "$task_watch_pid"
  fi
  if [[ -n $cursor ]]; then
    verify_observer_outage_timeline "$timeline" "$cursor" "$prefix-stale-task.json" "$timeline-fresh-job.json"
  fi
  jq -es --arg head "$revised" --argjson failure "$ci_failures" '
    .[0] as $before | .[1] as $after |
    $after.id == $before.id and $before.observation.worktree == "clean" and $after.observation.worktree == "dirty" and
    $before.review.evidence.ci == "passing" and $after.review.evidence.ci == "failing" and
    $before.review.evidence.failure_diagnostics == null and
    $after.review.evidence.failure_diagnostics == ($failure | .checks |= map(select(.source == "check_run"))) and
    $before.review.evidence.head_sha == $head and $after.review.evidence.head_sha == $head and
    $before.review.link == $after.review.link and $before.review.epoch == $after.review.epoch
  ' "$shared_before" "$shared_after" >/dev/null

  watcher_processes "$owner" worker >"$evidence_dir/recover-worker-live.json"
  watcher_processes "$observer" ci >"$evidence_dir/recover-ci-live.json"
  for kind in worker ci; do
    jq -es 'all(.[]; length == 1) and .[0][0] != .[1][0]' \
      "$evidence_dir/recover-$kind-dead.json" "$evidence_dir/recover-$kind-live.json" >/dev/null
  done
  test "$(as_pilot job "$job" --local | jq -ce '.receipt | {session_id, session_key, request_id}')" = "$original_receipt"
  test "$(receive_count)" -eq "$before_publishes"
  test "$(bare_git rev-parse "$feature_ref")" = "$revised"
  test "$(bare_git rev-parse refs/heads/dev)" = "$base"
  model_counts >"$model_after"
  jq -es 'length == 2 and .[0] == .[1]' "$model_before" "$model_after" >/dev/null
  forge_json audit >"$audited_after"
  jq -es --arg sha "$revised" --argjson offset "$read_offset" '
    .[0] as $before | .[1] as $after |
    $after.writes == $before.writes and
    ($after.reads[$offset:] | length > 0 and
      all(.[]; .actor == "observer" and
        (.endpoint | test("/pulls/7$|/commits/" + $sha + "/(check-runs|status)\\?"))) and
      ([.[] | select(.endpoint | contains("/check-runs?"))] | length) == 1)
  ' "$audited_before" "$audited_after" >/dev/null

  # Leave a dormant opted-in binding for the membership-revocation case.
  watcher_processes "$observer" ci kill >/dev/null
  wait_for 'the second CI watcher exits' 80 0.25 watcher_count "$observer" ci 0
  docker exec "$owner" rm -- "$marker" /tmp/swarm-recovery-failing-sha
  wait_for 'the restored observer reports the clean checkout' 100 0.25 watcher_worktree_is clean
  as_reviewer review "$job" --expect-base "$base" --expect-head "$revised" |
    jq -e '.shared.evidence | .ci == "passing" and .failure_diagnostics == null' >/dev/null
  printf '%s\n' 'Explicit recovery restored one job observer and one checks-only CI watcher across concurrent calls.'
}

verify_watcher_recovery_lifecycle() {
  local request_count revocable_job watch_pid watch_status=0
  local revocable_stream="$evidence_dir/private-watch-before-revoke.jsonl"
  local revocable_error="$evidence_dir/private-watch-revoked.log"
  wait_for 'the completed job observer exits' 100 0.25 watcher_count "$owner" worker 0
  as_pilot recover-watchers >"$evidence_dir/recover-finished.json"
  jq -e --arg job "$job" '
    any(.job_observers[]; .job == $job and .disposition == "finished")
  ' "$evidence_dir/recover-finished.json" >/dev/null
  watcher_count "$owner" worker 0

  if [[ $transport_mode == ssh ]]; then
    source "$scenario_dir/prepared-worktree-readiness.sh"
    run_prepared_worktree_readiness revocation-check
    revocable_job=$(jq -er .id "$evidence_dir/prepared-worktree-dispatched.json")
  else
    docker exec "$observer" sh -eu -c '
      git init -q -b dev /tmp/swarm-revocable-worker
      git -C /tmp/swarm-revocable-worker -c user.name=Fixture -c user.email=fixture@example.invalid \
        -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -qm fixture --allow-empty
      git -C /tmp/swarm-revocable-worker switch -q -c revocation-check
    '
    as_pilot add revocation-check --assignee observer --prompt 'Summarize this isolated fixture.' >/dev/null
    revocable_job=$(as_observer dispatch revocation-check --source grok \
      --cwd /tmp/swarm-revocable-worker --base dev | jq -er '.id')
  fi
  wait_for 'the observer owns a verified native worker' 120 0.25 \
    revocable_worker_ready "$revocable_job"
  if [[ $transport_mode == ssh ]]; then
    verify_linked_prepared_worktree revocation-check "$revocable_job"
  fi
  SWARM_FIXTURE_PROJECT_TIMEOUT=30 as_observer job "$revocable_job" --local --watch </dev/null \
    >"$revocable_stream" 2>"$revocable_error" &
  watch_pid=$!
  wait_for 'the revocable worker’s exact private watch receipt' 120 0.25 \
    private_watch_event "$revocable_stream" '
      .type == "snapshot" and (.receipt | {session_id, session_key, request_id}) == $verified and
        .live.session_key == $verified.session_key
    ' --argjson verified "$(jq -ce '.receipt | {session_id, session_key, request_id}' "$evidence_dir/revocable-job.json")"
  kill -0 "$watch_pid"
  if [[ $ci_inspection == 1 ]]; then
    begin_ci_inspection_revocation
  fi
  as_pilot revoke observer >/dev/null
  if [[ $ci_inspection == 1 ]]; then
    finish_ci_inspection_revocation
  fi
  wait "$watch_pid" || watch_status=$?
  test "$watch_status" -eq 1
  grep -Fq 'Could not verify access to the private job watch' "$revocable_error"
  private_watch_denied private-watch-after-revoke 'invalid|not available|forbidden' \
    "$observer" job "$revocable_job" --local --watch

  request_count=$(forge_json audit | jq -er .request_count)
  as_observer recover-watchers >"$evidence_dir/recover-revoked.json"
  jq -e --arg job "$job" '
    any(.ci_watchers[]; .job == $job and .disposition == "access_revoked")
  ' "$evidence_dir/recover-revoked.json" >/dev/null
  as_observer ci status "$job" | jq -e '
    .status == "access_revoked" and .last_error == "project_access_denied"
  ' >/dev/null
  watcher_count "$observer" ci 0
  test "$(forge_json audit | jq -er .request_count)" -eq "$request_count"
  if [[ $transport_mode == ssh ]]; then
    verify_revoked_prepared_worktree revocation-check "$revocable_job"
  fi
  printf '%s\n' 'Revoking the witness terminated its open private worker watch and denied another connection.'
}

revocable_worker_ready() {
  as_observer job "$1" --local >"$evidence_dir/revocable-job.json" &&
    jq -e '
      .receipt.status == "idle" and .receipt.creation_input_state == "accepted" and
      ([.receipt.session_id, .receipt.request_id, .receipt.session_key] | all(type == "string" and length > 0)) and
      .live.session_key == .receipt.session_key
    ' "$evidence_dir/revocable-job.json" >/dev/null
}
