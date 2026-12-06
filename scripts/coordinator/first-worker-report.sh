# Exercise a real runner that exits before its detached observer can report.

read_unobserved_worker() {
  local task=$1 worker_job=$2 output=$3
  as_reviewer task "$task" >"$output" &&
    jq -e --arg job "$worker_job" '
      (.jobs | length == 1 and (.[0] | .id == $job and .revision == 1 and .observation == null and .observed_at == null)) and
      ((.stale_job_reports // []) | index($job)) == null
    ' "$output" >/dev/null
}

exercise_first_worker_report() {
  local task=$1 worker_job=$2 runner=$3 dispatch_output=$4
  shift 4
  local prefix="$evidence_dir/first-worker-report"
  local grace=45 restart_delay=24 sweep_margin=15
  local project_id cursor board lock gate dispatch_pid watch_pid watch_result=0
  local started seen now restarted stale_seen

  source "$scenario_dir/outage-attention.sh"
  source "$scenario_dir/timeline-replay.sh"
  as_reviewer timeline "$task" >"$prefix-timeline-before.json"
  project_id=$(jq -er '.project_id | select(test("^[a-f0-9-]{36}$"))' "$prefix-timeline-before.json")
  cursor=$(jq -er '.through_revision | numbers' "$prefix-timeline-before.json")
  lock="/tmp/swarm-service/project-workers/$project_id/$runner/observer-$worker_job.lock"
  gate="/tmp/swarm-first-report-$worker_job"

  # The original observer uses the same nonblocking lease as a recovered observer.
  docker exec -d "$observer" sh -eu -c '
    umask 077
    mkdir -p "${1%/*}"
    exec 9<>"$1"
    flock -n 9
    : >"$2.ready"
    until test -f "$2.release"; do sleep 0.10; done
  ' sh "$lock" "$gate"
  wait_for 'the first observer lease is held' 40 0.25 docker exec "$observer" test -f "$gate.ready"

  SWARM_FIXTURE_PROJECT_TIMEOUT=120 as_reviewer task "$task" --watch </dev/null \
    >"$prefix-watch.jsonl" 2>"$prefix-watch.log" &
  watch_pid=$!
  wait_for 'the reviewer task watch sees no job before dispatch' 40 0.25 \
    private_watch_event "$prefix-watch.jsonl" '.task.id == $task and .jobs == []' --arg task "$task"

  started=$(docker exec "$owner" date +%s)
  as_observer "$@" </dev/null >"$dispatch_output" 2>"$prefix-dispatch.log" &
  dispatch_pid=$!
  wait_for 'the reviewer sees the admitted job without an observation' 40 0.25 \
    read_unobserved_worker "$task" "$worker_job" "$prefix-admitted.json"
  seen=$(docker exec "$owner" date +%s)
  board=$(jq -er '.board_revision | numbers' "$prefix-admitted.json")
  wait "$dispatch_pid"
  wait_for 'the original Grok worker has a native receipt while the observer lease is held' 80 0.25 \
    revocable_worker_ready "$worker_job"
  cp "$evidence_dir/revocable-job.json" "$prefix-private-before.json"
  wait_for 'the detached first observer exits without the lease' 40 0.25 watcher_count "$observer" worker 0 "$worker_job"
  wait_for 'the original task watch sees the worker before its first report' 20 0.25 \
    private_watch_event "$prefix-watch.jsonl" '
      any(.jobs[]; .id == $job and .observation == null and .observed_at == null) and
        ((.stale_job_reports // []) | index($job)) == null
    ' --arg job "$worker_job"

  now=$(docker exec "$owner" date +%s)
  if (( now < seen + restart_delay )); then sleep "$((seen + restart_delay - now))"; fi
  read_unobserved_worker "$task" "$worker_job" "$prefix-before-restart.json"
  stop_project
  serve
  restarted=$(docker exec "$owner" date +%s)
  (( restarted < started + grace )) || fail 'The project host did not restart within the original first-report grace period.'
  wait_for 'the restarted host retains the admitted job before its deadline' 20 0.25 \
    read_unobserved_worker "$task" "$worker_job" "$prefix-after-restart.json"

  wait_for 'the same reviewer watch shows the first report overdue' 85 0.5 \
    private_watch_event "$prefix-watch.jsonl" '
      (.stale_job_reports | index($job)) != null and
        any(.attention.items[]; .kind == "job_report_stale" and .job.job_id == $job)
    ' --arg job "$worker_job"
  stale_seen=$(docker exec "$owner" date +%s)
  jq -n --argjson started "$started" --argjson admitted_seen "$seen" --argjson restarted "$restarted" \
    --argjson stale_seen "$stale_seen" --argjson grace "$grace" --argjson sweep_margin "$sweep_margin" '
    {$started, $admitted_seen, $restarted, $stale_seen, grace_seconds:$grace, sweep_margin_seconds:$sweep_margin}
  ' >"$prefix-clock.json"
  (( stale_seen >= started + grace && stale_seen <= seen + grace + sweep_margin && stale_seen < restarted + grace )) ||
    fail 'The first worker report expired outside the original admission deadline window.'

  as_reviewer task "$task" >"$prefix-stale-task.json"
  as_observer attention >"$prefix-owner-attention.json"
  SWARM_FIXTURE_PROJECT_TEXT=1 as_reviewer attention >"$prefix-stale-attention.txt"
  grep -Fq 'First worker report overdue' "$prefix-stale-attention.txt"
  SWARM_FIXTURE_PROJECT_TEXT=1 as_reviewer job "$worker_job" >"$prefix-stale-job.txt"
  grep -Fq 'admitted  first worker report overdue' "$prefix-stale-job.txt"
  jq -es --arg job "$worker_job" '
    .[0] as $before | .[1] |
    .revision > $before.revision and .board_revision == $before.board_revision and
    .jobs == $before.jobs and .stale_job_reports == [$job]
  ' "$prefix-admitted.json" "$prefix-stale-task.json" >/dev/null
  verify_outage_attention "$prefix-stale-task.json" "$worker_job" "$task" "$runner" job_report_stale false
  jq -e --arg job "$worker_job" --arg task "$task" --arg owner "$runner" '
    [.items[] | select(.kind == "job_report_stale" and .job.job_id == $job)] |
      length == 1 and (.[0] | .job.task == $task and .job.owner_id == $owner and .job.report_stale and
      .job.observed_at == null and .next_action == {args:["project","observe",$job],runner_only:true})
  ' "$prefix-owner-attention.json" >/dev/null
  as_reviewer timeline "$task" --after "$cursor" >"$prefix-timeline-stale.json"
  jq -e --arg job "$worker_job" --arg owner "$runner" '
    [.events[] | select(.kind == "job_admitted" or .kind == "job_observed" or
      .kind == "job_reports_stale" or .kind == "job_report_recovered")] |
    length == 2 and (.[0] | .kind == "job_admitted" and .job == $job and .reported_by == $owner) and
    (.[1] | .kind == "job_reports_stale" and .jobs == [$job] and has("reported_by") and .reported_by == null)
  ' "$prefix-timeline-stale.json" >/dev/null

  docker exec "$observer" touch "$gate.release"
  wait_for 'the fixture releases the observer lease' 40 0.25 docker exec "$observer" flock -n "$lock" true
  as_observer observe "$worker_job" </dev/null >"$prefix-observe.log" 2>&1 &
  wait_for 'the same reviewer watch sees the first real report' 80 0.25 \
    private_watch_event "$prefix-watch.jsonl" '
      .revision > $stale and .board_revision == $board and ((.stale_job_reports // []) | index($job)) == null and
        (.jobs | length == 1 and (.[0] | .id == $job and .observed_at != null and .observation.has_session))
    ' --arg job "$worker_job" --argjson stale "$(jq -er .revision "$prefix-stale-task.json")" --argjson board "$board"
  watcher_processes "$reviewer" task terminate "$task" >/dev/null
  wait "$watch_pid" || watch_result=$?
  test "$watch_result" -eq 0 || test "$watch_result" -eq 143

  as_reviewer task "$task" >"$prefix-recovered-task.json"
  as_reviewer timeline "$task" --after "$cursor" >"$prefix-timeline-recovered.json"
  verify_observer_timeline_window "$prefix-timeline-recovered.json" "$prefix-timeline-before.json" "$task" "$cursor"
  verify_outage_attention "$prefix-recovered-task.json" "$worker_job" "$task" "$runner" '' false
  jq -es --arg job "$worker_job" --arg owner "$runner" '
    .[0].events as $stale | .[1].events |
    .[0:($stale | length)] == $stale and
    ([.[] | select(.kind == "job_admitted")] | length) == 1 and
    ([.[] | select(.kind == "job_reports_stale")] | length) == 1 and
    ([.[] | select(.kind == "job_report_recovered")] |
      length == 1 and (.[0] | .job == $job and .reported_by == $owner and
        .revision > $stale[-1].revision and .observation.has_session and .observation.worktree == "clean"))
  ' "$prefix-timeline-stale.json" "$prefix-timeline-recovered.json" >/dev/null
  revocable_worker_ready "$worker_job"
  jq -es '
    (map(.receipt | {request_id,session_id,session_key}) | .[0] == .[1]) and
    (map(.run.managed.request_id) | .[0] == .[1])
  ' "$prefix-private-before.json" "$evidence_dir/revocable-job.json" >/dev/null
  verify_shared_timeline_redaction "$prefix-timeline-stale.json" "$prefix-timeline-recovered.json"
  if grep -Fq -e "$(jq -er .receipt.session_id "$prefix-private-before.json")" \
    -e "$(jq -er .receipt.session_key "$prefix-private-before.json")" \
    -e "$(jq -er .receipt.request_id "$prefix-private-before.json")" -- \
    "$prefix-watch.jsonl" "$prefix-timeline-stale.json" "$prefix-timeline-recovered.json"; then
    fail 'The shared first-report evidence exposed a private worker receipt.'
  fi
  printf '%s\n' 'The SSH reviewer saw an overdue first report on the original deadline after host restart. The same Grok worker recovered.'
}
