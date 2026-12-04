# Sourced inside the Grok review fixture, with its project and forge helpers available.

watcher_processes() {
  local client=$1 kind=$2 mode=${3:-list}
  docker exec "$client" /fixture/out/bun -e '
    const fs = require("node:fs");
    const [kind, job, mode] = process.argv.slice(1);
    const processes = fs.readdirSync("/proc").filter((pid) => /^\d+$/.test(pid)).flatMap((pid) => {
      try {
        const args = fs.readFileSync(`/proc/${pid}/cmdline`, "utf8").split("\0").slice(0, -1);
        if (args[0] !== "/fixture/out/tokn-swarm" || !args.includes("project") ||
            !args.includes("/tmp/swarm-profile")) return [];
        const match = kind === "ci"
          ? args.at(-4) === "ci" && args.at(-3) === "observe" && args.at(-2) === job
          : args.at(-2) === "observe" && args.at(-1) === job;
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
    if (mode === "kill") {
      if (processes.length !== 1) throw new Error(`Expected exactly one ${kind} observer before killing it`);
      process.kill(processes[0].pid, "SIGKILL");
    }
    console.log(JSON.stringify(processes));
  ' "$kind" "$job" "$mode"
}

watcher_count() {
  watcher_processes "$1" "$2" | jq -e --argjson count "$3" 'length == $count' >/dev/null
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

exercise_watcher_recovery() {
  local kind read_offset before_publishes original_receipt marker="$checkout/.fixture-recover-marker"
  local audited_before="$evidence_dir/recover-forge-before.json" audited_after="$evidence_dir/recover-forge-after.json"
  local model_before="$evidence_dir/recover-model-before.json" model_after="$evidence_dir/recover-model-after.json"
  local shared_before="$evidence_dir/recover-shared-before.json" shared_after="$evidence_dir/recover-shared-after.json"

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

  watcher_processes "$owner" worker kill >"$evidence_dir/recover-worker-dead.json"
  watcher_processes "$observer" ci kill >"$evidence_dir/recover-ci-dead.json"
  wait_for 'the original job observer exits' 80 0.25 watcher_count "$owner" worker 0
  wait_for 'the original CI watcher exits' 80 0.25 watcher_count "$observer" ci 0
  as_observer ci status "$job" >"$evidence_dir/recover-ci-inactive.json"
  jq -e '.status == "inactive"' "$evidence_dir/recover-ci-inactive.json" >/dev/null

  docker exec "$owner" sh -eu -c '
    test ! -e "$1"
    : >"$1"
    printf "%s\n" "$2" >/tmp/swarm-recovery-failing-sha
  ' sh "$marker" "$revised"
  watcher_worktree_is clean
  review_attention as_reviewer open_review "$revised" passing
  as_reviewer job "$job" >"$shared_before"
  before_publishes=$(receive_count)
  forge_json audit >"$audited_before"
  model_counts >"$model_before"
  read_offset=$(jq -er '.reads | length' "$audited_before")

  watcher_race as_pilot job_observers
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

  docker exec "$observer" sh -eu -c '
    git init -q -b dev /tmp/swarm-revocable-worker
    git -C /tmp/swarm-revocable-worker -c user.name=Fixture -c user.email=fixture@example.invalid \
      -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -qm fixture --allow-empty
    git -C /tmp/swarm-revocable-worker switch -q -c revocation-check
  '
  as_pilot add revocation-check --assignee observer --prompt 'Summarize this isolated fixture.' >/dev/null
  revocable_job=$(as_observer dispatch revocation-check --source grok \
    --cwd /tmp/swarm-revocable-worker --base dev | jq -er '.id')
  wait_for 'the observer owns a verified native worker' 120 0.25 \
    revocable_worker_ready "$revocable_job"
  SWARM_FIXTURE_PROJECT_TIMEOUT=30 as_observer job "$revocable_job" --local --watch </dev/null \
    >"$revocable_stream" 2>"$revocable_error" &
  watch_pid=$!
  wait_for 'the revocable worker’s exact private watch receipt' 120 0.25 \
    private_watch_event "$revocable_stream" '
      .type == "snapshot" and (.receipt | {session_id, session_key, request_id}) == $verified and
        .live.session_key == $verified.session_key
    ' --argjson verified "$(jq -ce '.receipt | {session_id, session_key, request_id}' "$evidence_dir/revocable-job.json")"
  kill -0 "$watch_pid"
  as_pilot revoke observer >/dev/null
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
