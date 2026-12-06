# Check the observation alert in a project queue or a task's scoped queue.
verify_outage_attention() {
  local view=$1 job=$2 task=$3 owner_id=$4 kind=$5 runner_only=$6
  jq -e --arg job "$job" --arg task "$task" --arg owner "$owner_id" \
    --arg kind "$kind" --argjson runner_only "$runner_only" '
    [(.attention // .).items[] | select(.job.job_id == $job and
      (.kind == "job_unavailable" or .kind == "job_report_stale"))] |
    if $kind == "" then length == 0 else
      length == 1 and (.[0] |
        .kind == $kind and .job.task == $task and .job.owner_id == $owner and
        .next_action == {
          args: (["project", "job", $job] + (if $runner_only then ["--local"] else [] end)),
          runner_only: $runner_only
        })
    end
  ' "$view" >/dev/null
}
