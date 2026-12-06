# Follow the reviewer through a project-only SSH outage during the first revision.

ssh_review_watch_process() {
  local action=$1 expected=${2:-}
  docker exec "$reviewer" /fixture/out/bun -e '
    const fs = require("node:fs");
    const [action, file, expected] = process.argv.slice(1);
    const pid = Number(fs.readFileSync(file, "utf8").trim());
    if (!Number.isSafeInteger(pid) || pid <= 1) process.exit(1);
    const previous = expected ? JSON.parse(expected) : null;
    if (previous && previous.pid !== pid) process.exit(1);
    const path = "/proc/" + pid;
    function identity() {
      try {
        const stat = fs.readFileSync(path + "/stat", "utf8");
        const fields = stat.slice(stat.lastIndexOf(") ") + 2).split(" ");
        if (["Z", "X", "x"].includes(fields[0])) return null;
        const exe = fs.readlinkSync(path + "/exe");
        const args = fs.readFileSync(path + "/cmdline", "utf8").split("\0").slice(0, -1);
        return { pid, start_ticks: fields[19], exe, args };
      } catch (error) {
        if (error.code === "ENOENT" || error.code === "ESRCH") return null;
        throw error;
      }
    }
    const current = identity();
    if (action === "gone") process.exit(!current || current.start_ticks !== previous.start_ticks ? 0 : 1);
    if (!current || current.exe !== "/fixture/out/tokn-coordinator" || !/^\d+$/.test(current.start_ticks) ||
        !current.args.includes("project") || !current.args.includes("/tmp/swarm-profile") ||
        current.args.slice(-3).join(" ") !== "task export-a --watch") process.exit(1);
    if (action === "capture") {
      console.log(JSON.stringify({ pid, start_ticks: current.start_ticks }));
    } else {
      if (!previous || previous.start_ticks !== current.start_ticks) process.exit(1);
      if (action === "terminate") process.kill(pid, "SIGTERM");
      else if (action !== "same") process.exit(1);
    }
  ' "$action" "$ssh_review_watch_pid_file" "$expected"
}

capture_ssh_review_watch_identity() {
  local identity
  identity=$(ssh_review_watch_process capture) || return 1
  [[ -n $identity ]] || return 1
  jq -e '(.pid | type == "number" and . > 1) and (.start_ticks | test("^[0-9]+$"))' \
    <<<"$identity" >/dev/null || return 1
  ssh_review_watch_identity=$identity
}

ssh_review_fixture_services() {
  docker exec "$reviewer" /fixture/out/bun -e '
    const [model, forge] = await Promise.all([
      fetch("http://127.0.0.1:7670/counts", { signal: AbortSignal.timeout(2000) }),
      fetch("http://127.0.0.1:7671/ready", { signal: AbortSignal.timeout(2000) }),
    ]);
    if (!model.ok || !forge.ok ||
        typeof (await model.json()).requests !== "number" || (await forge.json()).ready !== true) process.exit(1);
    console.log(JSON.stringify({ model_ready: true, forge_ready: true }));
  '
}

ssh_review_watch_client_finished() {
  ! kill -0 "$ssh_review_watch_client_pid" 2>/dev/null
}

finish_ssh_review_watch() {
  local status=0
  ssh_review_watch_process terminate "$ssh_review_watch_identity"
  wait_for 'the reviewer task watch exits inside its container' 40 0.25 \
    ssh_review_watch_process gone "$ssh_review_watch_identity"
  wait_for 'the reviewer Docker watch client exits' 40 0.25 ssh_review_watch_client_finished
  wait "$ssh_review_watch_client_pid" || status=$?
  test "$status" -eq 0 || test "$status" -eq 143
  docker exec "$reviewer" rm -- "$ssh_review_watch_pid_file"
}

disconnect_ssh_review_watch() {
  local prefix="$evidence_dir/ssh-review-watch"
  ssh_review_watch_pid_file=/tmp/swarm-ssh-review-watch.pid
  docker exec "$reviewer" test ! -e "$ssh_review_watch_pid_file"
  forge_json audit >"$prefix-forge-before.json"
  SWARM_FIXTURE_FORGE_ACTOR= SWARM_FIXTURE_PROJECT_PID_FILE="$ssh_review_watch_pid_file" \
    project "$reviewer" task export-a --watch </dev/null >"$prefix.jsonl" 2>"$prefix.err" &
  ssh_review_watch_client_pid=$!
  wait_for 'the native reviewer task watch starts' 40 0.25 capture_ssh_review_watch_identity
  printf '%s\n' "$ssh_review_watch_identity" >"$prefix-process.json"
  wait_for 'the SSH reviewer sees the old failing head' 80 0.25 private_watch_event "$prefix.jsonl" '
    .task.id == "export-a" and any(.reviews[]; .job == $job and
      (.evidence | .base_sha == $base and .head_sha == $head and .ci == "failing" and .failure_diagnostics == $failures))
  ' --arg job "$job" --arg base "$base" --arg head "$old" --argjson failures "$ci_failures"
  jq -ces --arg job "$job" --arg head "$old" '
    last(.[] | select(any(.reviews[]; .job == $job and .evidence.head_sha == $head and .evidence.ci == "failing")))
  ' "$prefix.jsonl" >"$prefix-failing.json"
  verify_export_a_task_trace "$prefix-failing.json" "$reviewer_id"
  verify_open_task_review "$prefix-failing.json" "$old" failing ci_failing "$ci_failures"
  ssh_review_failing_revision=$(jq -er '.revision | numbers' "$prefix-failing.json")
  if docker exec "$reviewer" /fixture/out/bun -e '
    const socket = await Bun.connect({ hostname: process.argv[1], port: 7668, socket: { data() {} } });
    socket.end();
  ' "$swarm_ssh_alias" >"$evidence_dir/ssh-direct.log" 2>&1; then
    fail 'The reviewer reached the running project directly on the owner bridge address.'
  fi
  grep -Fq ECONNREFUSED "$evidence_dir/ssh-direct.log"

  stop_swarm_ssh_tunnel "$reviewer"
  if SWARM_FIXTURE_FORGE_ACTOR= SWARM_FIXTURE_PROJECT_TIMEOUT=10 project "$reviewer" task export-a \
    >"$evidence_dir/ssh-disconnected.json" 2>"$evidence_dir/ssh-disconnected.err"; then
    fail 'The reviewer read the project with its SSH forward down.'
  fi
  test ! -s "$evidence_dir/ssh-disconnected.json"
  grep -Fq 'Could not confirm the local project request' "$evidence_dir/ssh-disconnected.err"
  ssh_review_watch_process same "$ssh_review_watch_identity"
  ssh_review_fixture_services >"$prefix-fixture-while-down.json"
  forge_json audit >"$prefix-forge-while-down.json"
  jq -es '.[0].request_count == .[1].request_count' \
    "$prefix-forge-before.json" "$prefix-forge-while-down.json" >/dev/null
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
}

resume_ssh_review_watch() {
  local prefix="$evidence_dir/ssh-review-watch"
  ssh_review_watch_process same "$ssh_review_watch_identity"
  ssh_review_fixture_services >"$prefix-fixture-after-host-restart.json"
  if private_watch_event "$prefix.jsonl" '
    any(.reviews[]; .job == $job and .evidence.head_sha == $head)
  ' --arg job "$job" --arg head "$revised"; then
    fail 'The reviewer watch received the published revision while its project forward was down.'
  fi
  forge_json audit >"$prefix-forge-before-resume.json"
  start_swarm_ssh_tunnel "$reviewer"
  wait_for 'the same SSH task watch sees the passing head' 120 0.25 private_watch_event "$prefix.jsonl" '
    .task.id == "export-a" and .revision > $after and any(.reviews[]; .job == $job and
      (.evidence | .base_sha == $base and .head_sha == $head and .ci == "passing" and .failure_diagnostics == null))
  ' --arg job "$job" --arg base "$base" --arg head "$revised" --argjson after "$ssh_review_failing_revision"
  ssh_review_watch_process same "$ssh_review_watch_identity"
  finish_ssh_review_watch
  jq -es --arg member "$reviewer_id" --arg job "$job" '
    .[0] as $first | length >= 2 and $first.member_id == $member and
      all(.[]; .project_id == $first.project_id and .member_id == $member and .task.id == "export-a" and
        ([.jobs[].id] == [$job]) and ([.reviews[].job] == [$job])) and
      ([.[].revision] | . == (unique | sort))
  ' "$prefix.jsonl" >/dev/null
  jq -ces --arg job "$job" --arg base "$base" --arg head "$revised" --argjson after "$ssh_review_failing_revision" '
    first(.[] | select(.revision > $after and any(.reviews[]; .job == $job and
      (.evidence | .base_sha == $base and .head_sha == $head and .ci == "passing" and .failure_diagnostics == null))))
  ' "$prefix.jsonl" >"$prefix-passing.json"
  verify_export_a_task_trace "$prefix-passing.json" "$reviewer_id"
  verify_open_task_review "$prefix-passing.json" "$revised" passing open_review null
  verify_task_view_redaction "$prefix.jsonl"
  forge_json audit >"$prefix-forge-after-resume.json"
  jq -es '
    .[0].writes == .[1].writes and .[1].writes == .[2].writes and .[1].request_count == .[2].request_count
  ' "$prefix-forge-before.json" "$prefix-forge-before-resume.json" "$prefix-forge-after-resume.json" >/dev/null
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
  printf '%s\n' 'The same credential-free reviewer task watch recovered over SSH and saw the passing head on the original worker.'
}

verify_ssh_review_squash() {
  jq -ces --arg job "$job" '
    .[0] as $watch | .[1] as $merge | ($watch.reviews[] | select(.job == $job).evidence) as $evidence |
    select($evidence.ci == "passing" and $merge.reviewed_base == $evidence.base_sha and
      $merge.reviewed_head == $evidence.head_sha and $merge.merge_parent == $evidence.base_sha) |
    {project_id:$watch.project_id, member_id:$watch.member_id, revision:$watch.revision,
      job:$job, base_sha:$evidence.base_sha, head_sha:$evidence.head_sha, merge_commit:$merge.merge_commit}
  ' "$evidence_dir/ssh-review-watch-passing.json" "$evidence_dir/merge.json" >"$evidence_dir/ssh-review-squash.json"
}
