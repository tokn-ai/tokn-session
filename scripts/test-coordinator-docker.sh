#!/usr/bin/env bash
# Run the native Coordinator acceptance fixtures in account-free Linux containers.
set -Eeuo pipefail
umask 077

usage() {
  cat <<'USAGE'
Usage: scripts/test-coordinator-docker.sh [--provider grok|pi|opencode] [--transport loopback|ssh] --artifacts DIRECTORY
       scripts/test-coordinator-docker.sh [--provider grok|pi|opencode] [--transport loopback|ssh] --build

Artifact mode expects Linux bun, tokn-session, and tokn-coordinator executables in
DIRECTORY. Build mode takes a Linux SWARM_BUN_BIN and builds Tokn from the
current tracked checkout in a fresh Docker container.
The builder downloads locked dependencies and receives no account credentials.
Set SWARM_CARGO_VENDOR to a Cargo vendor directory with its generated
config.toml for an offline build.

The default Grok review scenario takes grok in DIRECTORY or SWARM_GROK_BIN
in build mode. The Pi direct-worker scenario takes SWARM_PI_RUNTIME, a Linux
runtime directory containing node and the @earendil-works/pi-coding-agent
package installed under runtime/node_modules. The OpenCode direct-worker
scenario takes opencode in DIRECTORY or SWARM_OPENCODE_BIN in either mode.
Set SWARM_FIXTURE_MERGE_CASE to base_moved, readback_failure, poll_failure, or
blocked_ci to exercise an intervening base push, a one-time read outage, or
a required-check rejection and retry in the Grok scenario.
Set SWARM_FIXTURE_INTERRUPT_ACTIVE_WORKER=1 to stop the reviewer’s runner
during a Grok worker turn and verify recovery of the original worker.
Set SWARM_FIXTURE_OBSERVER_OUTAGE=1 to stop a Grok job observer and verify
that a teammate's task watch shows the stale report and its recovery.
Set SWARM_FIXTURE_FOLLOW_UP_RECEIPTS=1 to exercise recovery of private
follow-ups after a lost result and verify that a replay sends no second input.
Set SWARM_FIXTURE_STOP_RECEIPTS=1 to recover interrupted Stops on real Grok
workers and coordinators and verify each replay leaves the later turn running.
Set SWARM_FIXTURE_ANSWER_RECEIPTS=1 to verify lost private worker answers
with a native Grok permission or OpenCode question.
Set SWARM_FIXTURE_INTERACTIVE_ANSWERS=1 to exercise private terminal answers
from shared attention with native Grok and OpenCode workers.
Set SWARM_FIXTURE_TASK_INTAKE=1 to verify private selected-task input and
receipt recovery with native Grok or OpenCode coordinators.
Set SWARM_FIXTURE_WORKSPACE_TASK_INTAKE=1 with Grok or OpenCode --artifacts
to exercise desktop task intake and shared handoff. Include the Linux
dashboard-task-intake example executable in DIRECTORY.
Set SWARM_FIXTURE_WORKSPACE_COORDINATOR_START=1 with Grok or OpenCode
--artifacts to start both private coordinators through the Viewer API and
recover a lost startup reply. Include dashboard-coordinator-start in DIRECTORY.
Set SWARM_FIXTURE_WORKSPACE_COORDINATOR_CONVERSATION=1 with Grok or OpenCode
--artifacts to open each teammate’s private transcript from the same task, answer
a native permission, and verify reconnect and isolation. Include
dashboard-coordinator-conversation in DIRECTORY.
Set SWARM_FIXTURE_OPENCODE_SEND_RECOVERY=1 to interrupt a disposable OpenCode
runtime before native admission and verify exact worker and coordinator recovery.
Set SWARM_FIXTURE_OPENCODE_PEER_ROUTE=1 to recover a routed OpenCode peer
request after losing the native acknowledgement and answer it through its tool.
Set SWARM_FIXTURE_MANUAL_FEEDBACK_RECOVERY=1 to interrupt a manual Grok feedback
delivery and recover its original native result after the revised head passes CI.
Set SWARM_FIXTURE_REPORTED_REVIEW_DECISIONS=1 to share recovered GitHub review
decisions on the original and revised heads in the Grok scenario.
Set SWARM_FIXTURE_VERIFIED_INTEGRATION_CLOSE=1 to close the exact reviewed
squash in the Grok SSH scenario. Combine with base_moved to reject wrong ancestry.
Set SWARM_FIXTURE_WORKSPACE_INTEGRATION_CLOSE=1 with Grok SSH --artifacts to
close an exact squash through the Viewer and reopen the saved completion on both
profiles. Include dashboard-integration-close in DIRECTORY. Use base_moved
to exercise rejection of a squash onto a different parent.
Set SWARM_FIXTURE_PINNED_REVIEW_HANDOFF=1 to hand off exact PR revisions between
teammates in the Grok SSH scenario.
Set SWARM_FIXTURE_MERGE_STATUS=1 to inspect the exact PR merge status without
changing the forge, shared project, or local merge attempt in the Grok scenario.
Set SWARM_FIXTURE_MERGE_REVALIDATION=1 to verify authorization before squash
and recover the original account and commit pair after an interrupted result.
This Grok scenario uses the poll_failure merge variant.
Set SWARM_FIXTURE_REVIEW_REVALIDATION=1 to hold a fresh review during project
revocation or a PR revision change, then verify recovery of existing receipts.
This requires the Grok SSH scenario.
Set SWARM_FIXTURE_DISPATCH_RECOVERY=1 to interrupt direct dispatch before
project admission, after admission, and after native creation over Grok SSH.
Set SWARM_FIXTURE_CI_INSPECTION=1 to read exact check and status details in the
Grok scenario and verify they remain private after PR updates and revocation.
Set SWARM_FIXTURE_WORKSPACE_REVIEW=1 with Grok SSH --artifacts to exercise the
desktop workspace feedback API. Include the Linux dashboard-review
example executable in DIRECTORY.
Set SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS=1 with Grok SSH --artifacts to
approve the revised pin, recover the exact approval, and verify the squash
after an interrupted forge poll. Include dashboard-review-actions in DIRECTORY.
Set SWARM_FIXTURE_WORKSPACE_DISPATCH=1 with Grok SSH --artifacts to exercise
desktop dispatch, exact recovery and independent progress observation. Include
the Linux dashboard-dispatch example executable in DIRECTORY.

The Docker host needs jq and a cached rust:1.99.0-trixie image. Use
--transport ssh with Grok to run on distinct networks connected by pinned SSH
forwards. Build the tokn-coordinator-ssh-fixture:local runtime from
scripts/coordinator/fixtures/ssh.Dockerfile. Loopback is the default transport.
Set SWARM_RUNTIME_IMAGE or SWARM_BUILDER_IMAGE to select a cached image.
Logs and results are stored under target/coordinator-docker.
USAGE
}

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

provider=grok
transport_mode=loopback
while [[ ${1:-} == --provider || ${1:-} == --transport ]]; do
  [[ $# -ge 2 ]] || fail "$1 requires a value."
  case $1 in
    --provider) provider=$2 ;;
    --transport) transport_mode=$2 ;;
  esac
  shift 2
done
case $provider in
  grok|pi|opencode) ;;
  *) fail 'Choose grok, pi, or opencode after --provider.' ;;
esac
case $transport_mode in
  loopback) ;;
  ssh) [[ $provider == grok ]] || fail 'SSH transport requires the Grok review scenario.' ;;
  *) fail 'Choose loopback or ssh after --transport.' ;;
esac
workspace_review_actions=${SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS:-0}
case $workspace_review_actions in
  0) default_merge_case=exact ;;
  1)
    [[ $provider == grok && $transport_mode == ssh ]] || fail 'Workspace review actions require the Grok SSH scenario.'
    default_merge_case=poll_failure
    ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS.' ;;
esac
merge_revalidation=${SWARM_FIXTURE_MERGE_REVALIDATION:-0}
case $merge_revalidation in
  0) merge_case=${SWARM_FIXTURE_MERGE_CASE:-$default_merge_case} ;;
  1)
    [[ $provider == grok ]] || fail 'Merge revalidation requires the Grok review scenario.'
    merge_case=${SWARM_FIXTURE_MERGE_CASE:-poll_failure}
    [[ $merge_case == poll_failure ]] || fail 'Merge revalidation uses the poll_failure merge variant.'
    ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_MERGE_REVALIDATION.' ;;
esac
case $merge_case in
  exact) ;;
  base_moved|readback_failure|poll_failure|blocked_ci)
    [[ $provider == grok ]] || fail 'Merge variants require the Grok review scenario.'
    ;;
  *) fail 'Choose exact, base_moved, readback_failure, poll_failure, or blocked_ci for SWARM_FIXTURE_MERGE_CASE.' ;;
esac
if [[ $workspace_review_actions == 1 && ( $merge_case != poll_failure || $merge_revalidation == 1 ) ]]; then
  fail 'Workspace review actions use the poll_failure variant without the CLI merge revalidation scenario.'
fi
review_revalidation=${SWARM_FIXTURE_REVIEW_REVALIDATION:-0}
case $review_revalidation in
  0) ;;
  1) [[ $provider == grok && $transport_mode == ssh ]] || fail 'Review revalidation requires the Grok SSH scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_REVIEW_REVALIDATION.' ;;
esac
dispatch_recovery=${SWARM_FIXTURE_DISPATCH_RECOVERY:-0}
case $dispatch_recovery in
  0) ;;
  1) [[ $provider == grok && $transport_mode == ssh ]] || fail 'Dispatch recovery requires the Grok SSH scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_DISPATCH_RECOVERY.' ;;
esac
interrupt_active_worker=${SWARM_FIXTURE_INTERRUPT_ACTIVE_WORKER:-0}
case $interrupt_active_worker in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Active-worker interruption requires the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_INTERRUPT_ACTIVE_WORKER.' ;;
esac
observer_outage=${SWARM_FIXTURE_OBSERVER_OUTAGE:-0}
case $observer_outage in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Observer outage requires the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_OBSERVER_OUTAGE.' ;;
esac
case ${SWARM_FIXTURE_FOLLOW_UP_RECEIPTS:-0} in
  0|1) ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_FOLLOW_UP_RECEIPTS.' ;;
esac
stop_receipts=${SWARM_FIXTURE_STOP_RECEIPTS:-0}
case $stop_receipts in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Stop receipts require the Grok scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_STOP_RECEIPTS.' ;;
esac
case ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Answer receipts require Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_ANSWER_RECEIPTS.' ;;
esac
case ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Interactive answers require Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_INTERACTIVE_ANSWERS.' ;;
esac
case ${SWARM_FIXTURE_TASK_INTAKE:-0} in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Task intake requires Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_TASK_INTAKE.' ;;
esac
workspace_task_intake=${SWARM_FIXTURE_WORKSPACE_TASK_INTAKE:-0}
case $workspace_task_intake in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Workspace task intake requires Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_TASK_INTAKE.' ;;
esac
workspace_coordinator_start_enabled=${SWARM_FIXTURE_WORKSPACE_COORDINATOR_START:-0}
case $workspace_coordinator_start_enabled in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Workspace coordinator start requires Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_COORDINATOR_START.' ;;
esac
workspace_coordinator_conversation=${SWARM_FIXTURE_WORKSPACE_COORDINATOR_CONVERSATION:-0}
case $workspace_coordinator_conversation in
  0) ;;
  1) [[ $provider == grok || $provider == opencode ]] || fail 'Workspace coordinator conversations require Grok or OpenCode.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_COORDINATOR_CONVERSATION.' ;;
esac
case ${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0} in
  0) ;;
  1) [[ $provider == opencode ]] || fail 'OpenCode send recovery requires the OpenCode scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_OPENCODE_SEND_RECOVERY.' ;;
esac
opencode_peer_route=${SWARM_FIXTURE_OPENCODE_PEER_ROUTE:-0}
case $opencode_peer_route in
  0) ;;
  1) [[ $provider == opencode ]] || fail 'OpenCode peer routing requires the OpenCode scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_OPENCODE_PEER_ROUTE.' ;;
esac
manual_feedback_recovery=${SWARM_FIXTURE_MANUAL_FEEDBACK_RECOVERY:-0}
case $manual_feedback_recovery in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Manual feedback recovery requires the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_MANUAL_FEEDBACK_RECOVERY.' ;;
esac
reported_review_decisions=${SWARM_FIXTURE_REPORTED_REVIEW_DECISIONS:-0}
case $reported_review_decisions in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Reported review decisions require the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_REPORTED_REVIEW_DECISIONS.' ;;
esac
verified_integration_close=${SWARM_FIXTURE_VERIFIED_INTEGRATION_CLOSE:-0}
case $verified_integration_close in
  0) ;;
  1) [[ $provider == grok && $transport_mode == ssh ]] || fail 'Verified integration close requires the Grok SSH review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_VERIFIED_INTEGRATION_CLOSE.' ;;
esac
workspace_integration_close=${SWARM_FIXTURE_WORKSPACE_INTEGRATION_CLOSE:-0}
case $workspace_integration_close in
  0) ;;
  1)
    [[ $provider == grok && $transport_mode == ssh ]] || fail 'Workspace integration close requires the Grok SSH scenario.'
    verified_integration_close=1
    ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_INTEGRATION_CLOSE.' ;;
esac
pinned_review_handoff=${SWARM_FIXTURE_PINNED_REVIEW_HANDOFF:-0}
case $pinned_review_handoff in
  0) ;;
  1) [[ $provider == grok && $transport_mode == ssh ]] || fail 'Pinned review handoff requires the Grok SSH review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_PINNED_REVIEW_HANDOFF.' ;;
esac
merge_status_check=${SWARM_FIXTURE_MERGE_STATUS:-0}
case $merge_status_check in
  0) ;;
  1) [[ $provider == grok ]] || fail 'Merge status requires the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_MERGE_STATUS.' ;;
esac
ci_inspection=${SWARM_FIXTURE_CI_INSPECTION:-0}
case $ci_inspection in
  0) ;;
  1) [[ $provider == grok ]] || fail 'CI inspection requires the Grok review scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_CI_INSPECTION.' ;;
esac
workspace_review=${SWARM_FIXTURE_WORKSPACE_REVIEW:-0}
case $workspace_review in
  0) ;;
  1)
    [[ $provider == grok && $transport_mode == ssh && $manual_feedback_recovery == 0 ]] ||
      fail 'Workspace review requires the Grok SSH scenario with automatic feedback routing.'
    ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_REVIEW.' ;;
esac
workspace_dispatch=${SWARM_FIXTURE_WORKSPACE_DISPATCH:-0}
case $workspace_dispatch in
  0) ;;
  1) [[ $provider == grok && $transport_mode == ssh ]] || fail 'Workspace dispatch requires the Grok SSH scenario.' ;;
  *) fail 'Choose 0 or 1 for SWARM_FIXTURE_WORKSPACE_DISPATCH.' ;;
esac

case "${1:-}" in
  --help|-h) usage; exit 0 ;;
  --artifacts)
    [[ $# == 2 && -d "$2" ]] || fail 'Provide a directory of Linux executables after --artifacts.'
    artifact_dir=$(cd "$2" && pwd -P)
    ;;
  --build)
    [[ $# == 1 ]] || fail '--build takes no arguments.'
    [[ $workspace_review == 0 ]] || fail 'Workspace review requires --artifacts with the prebuilt example executable.'
    [[ $workspace_review_actions == 0 ]] || fail 'Workspace review actions require --artifacts with the prebuilt example executable.'
    [[ $workspace_integration_close == 0 ]] || fail 'Workspace integration close requires --artifacts with the prebuilt example executable.'
    [[ $workspace_dispatch == 0 ]] || fail 'Workspace dispatch requires --artifacts with the prebuilt example executable.'
    [[ $workspace_task_intake == 0 ]] || fail 'Workspace task intake requires --artifacts with the prebuilt example executable.'
    [[ $workspace_coordinator_start_enabled == 0 ]] || fail 'Workspace coordinator start requires --artifacts with the prebuilt example executable.'
    [[ $workspace_coordinator_conversation == 0 ]] || fail 'Workspace coordinator conversations require --artifacts with the prebuilt example executable.'
    : "${SWARM_BUN_BIN:?Set SWARM_BUN_BIN to a Linux Bun executable.}"
    ;;
  *) usage >&2; exit 2 ;;
esac

repository_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
scenario_dir=$repository_root/scripts/coordinator
runtime_image=${SWARM_RUNTIME_IMAGE:-docker.io/library/rust:1.99.0-trixie}
builder_image=${SWARM_BUILDER_IMAGE:-$runtime_image}
if [[ $transport_mode == ssh ]]; then
  runtime_image=${SWARM_RUNTIME_IMAGE:-tokn-coordinator-ssh-fixture:local}
  [[ -r "$scenario_dir/ssh-network.sh" && -r "$scenario_dir/ssh-review-watch.sh" ]] ||
    fail 'The checkout is missing its Coordinator SSH test scripts.'
  source "$scenario_dir/ssh-network.sh"
fi
command -v docker >/dev/null || fail 'Install Docker before running acceptance.'
command -v jq >/dev/null || fail 'Install jq on the Docker host before running acceptance.'

if [[ $provider == grok ]]; then
  [[ -r "$scenario_dir/coordination.sh" && -r "$scenario_dir/recipient-handoff.sh" && -r "$scenario_dir/review.sh" ]] ||
    fail 'The checkout is missing its coordination, handoff, or review scenario.'
else
  [[ -r "$scenario_dir/direct-dispatch.sh" && -r "$scenario_dir/providers/$provider.sh" ]] ||
    fail 'The checkout is missing its Coordinator provider scenario.'
  if [[ $provider == opencode ]]; then
    [[ -r "$scenario_dir/opencode-coordination.sh" ]] ||
      fail 'The checkout is missing its OpenCode coordination scenario.'
  fi
fi
if ! docker image inspect "$runtime_image" >/dev/null 2>&1; then
  if [[ $transport_mode == ssh ]]; then
    fail "SSH runtime $runtime_image is not cached. Build it from scripts/coordinator/fixtures/ssh.Dockerfile."
  fi
  fail "Runtime image is not cached. Pull $runtime_image before running acceptance."
fi
mkdir -p "$repository_root/target/coordinator-docker"
evidence_dir=$(mktemp -d "$repository_root/target/coordinator-docker/acceptance.XXXXXX")
stage=$(mktemp -d "${TMPDIR:-/tmp}/tokn-coordinator-docker.XXXXXX")
stage=$(cd "$stage" && pwd -P)
mkdir "$stage/out"

owner=
reviewer=
observer=
builder=
network=

collect_log() {
  local container=$1 input=$2 output=$3
  [[ -n $container ]] || return 0
  docker exec "$container" sh -c 'if [ -f "$1" ]; then tail -n 60 "$1" | tail -c 32768; fi' sh "$input" \
    >"$evidence_dir/$output" 2>/dev/null || true
}

cleanup() {
  local status=$? container
  trap - EXIT
  trap - ERR
  set +e
  if (( status != 0 )); then
    collect_log "$owner" /tmp/model.log model.log
    if [[ $provider == opencode && -n $owner ]] && declare -F opencode_model_audit >/dev/null; then
      opencode_model_audit >"$evidence_dir/opencode-model-at-failure.json"
      opencode_creation_diagnostics
      if [[ -s "$evidence_dir/opencode-creation-proof.json" ]]; then
        printf '%s\n' 'Original OpenCode worker creation and exact replay passed before the later failure.' >&2
      fi
    fi
    collect_log "$owner" /tmp/synthetic-project-server.log project.log
    collect_log "$owner" /tmp/swarm-forge.log forge.log
    collect_log "$owner" /tmp/swarm-publish-transport.log git-transport.log
    if [[ $transport_mode == ssh ]]; then
      collect_log "$owner" /tmp/swarm-sshd.log sshd.log
      collect_log "$reviewer" /tmp/swarm-ssh/project.log reviewer-ssh.log
      collect_log "$reviewer" /tmp/swarm-ssh/fixture.log reviewer-fixture-ssh.log
      collect_log "$observer" /tmp/swarm-ssh/project.log observer-ssh.log
      collect_log "$observer" /tmp/swarm-ssh/fixture.log observer-fixture-ssh.log
    fi
    if [[ -f "$stage/build.log" ]]; then tail -c 32768 "$stage/build.log" >"$evidence_dir/build.log"; fi
    if [[ -f "$stage/assertions.log" ]]; then tail -n 10 "$stage/assertions.log" >&2; fi
    printf 'Coordinator Docker acceptance failed. Logs and results are in %s\n' "$evidence_dir" >&2
  fi
  for container in "$observer" "$reviewer" "$owner" "$builder"; do
    [[ -z $container ]] || docker rm -f "$container" >/dev/null 2>&1
  done
  [[ -z $network ]] || docker network rm "$network" >/dev/null 2>&1
  rm -rf -- "$stage"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'printf "Coordinator assertion failed at %s:%s\n" "${BASH_SOURCE[0]##*/}" "$LINENO" >> "$stage/assertions.log"' ERR

install_binary() {
  local input=$1 name=$2
  [[ -f $input && -x $input ]] || fail "Missing executable $name in the supplied Linux artifacts."
  install -m 755 "$input" "$stage/out/$name"
}

build_tokn() {
  local vendor binary
  local docker_args=(--pull never --cap-drop all --security-opt=no-new-privileges)
  local cargo_args=(build --locked --jobs 4 -p tokn-session-cli -p tokn-coordinator)
  docker image inspect "$builder_image" >/dev/null 2>&1 ||
    fail "Builder image is not cached. Pull $builder_image or supply --artifacts."
  mkdir "$stage/source"
  # Build a snapshot of tracked files. Stage no Git metadata or local state.
  git -C "$repository_root" ls-files --cached -z |
    tar --null --no-recursion -cf - -C "$repository_root" -T - |
    tar -xf - -C "$stage/source"
  if [[ -n ${SWARM_CARGO_VENDOR:-} ]]; then
    vendor=$(cd "$SWARM_CARGO_VENDOR" && pwd -P)
    [[ -r "$vendor/config.toml" ]] || fail 'Save the Cargo vendor configuration as config.toml in SWARM_CARGO_VENDOR.'
    docker_args+=(--network none --volume "$vendor:/fixture/vendor:ro")
    cargo_args+=(--offline --config /fixture/vendor/config.toml
      --config 'source.vendored-sources.directory="/fixture/vendor"')
  fi
  builder=$(docker run -d "${docker_args[@]}" \
    --volume "$stage/source:/fixture/source:ro" \
    --workdir /fixture/source \
    --env HOME=/tmp/swarm-builder-home --env CARGO_HOME=/tmp/swarm-cargo-home \
    --env CARGO_TARGET_DIR=/tmp/target --env CARGO_PROFILE_DEV_DEBUG=0 --env GIT_CONFIG_NOSYSTEM=1 \
    --env GIT_CONFIG_GLOBAL=/dev/null --env GIT_TERMINAL_PROMPT=0 \
    --env HTTP_PROXY= --env HTTPS_PROXY= --env ALL_PROXY= \
    --env http_proxy= --env https_proxy= --env all_proxy= \
    "$builder_image" sleep infinity)
  docker exec "$builder" cargo "${cargo_args[@]}" 2>&1 | tee "$stage/build.log"
  for binary in tokn-session tokn-coordinator; do
    docker cp "$builder:/tmp/target/debug/$binary" "$stage/out/$binary"
    chmod 755 "$stage/out/$binary"
  done
  docker rm -f "$builder" >/dev/null
  builder=
}

if [[ $1 == --artifacts ]]; then
  for binary in bun tokn-session tokn-coordinator; do
    install_binary "$artifact_dir/$binary" "$binary"
  done
  if [[ $workspace_review == 1 ]]; then
    install_binary "$artifact_dir/dashboard-review" dashboard-review
  fi
  if [[ $workspace_review_actions == 1 ]]; then
    install_binary "$artifact_dir/dashboard-review-actions" dashboard-review-actions
  fi
  if [[ $workspace_integration_close == 1 ]]; then
    install_binary "$artifact_dir/dashboard-integration-close" dashboard-integration-close
  fi
  if [[ $workspace_dispatch == 1 ]]; then
    install_binary "$artifact_dir/dashboard-dispatch" dashboard-dispatch
  fi
  if [[ $workspace_task_intake == 1 ]]; then
    install_binary "$artifact_dir/dashboard-task-intake" dashboard-task-intake
  fi
  if [[ $workspace_coordinator_start_enabled == 1 ]]; then
    install_binary "$artifact_dir/dashboard-coordinator-start" dashboard-coordinator-start
  fi
  if [[ $workspace_coordinator_conversation == 1 ]]; then
    install_binary "$artifact_dir/dashboard-coordinator-conversation" dashboard-coordinator-conversation
  fi
else
  install_binary "$SWARM_BUN_BIN" bun
fi

install_fixtures() {
  local mode=$1 fixture
  shift
  for fixture in "$@"; do
    [[ -f "$scenario_dir/fixtures/$fixture" ]] || fail "Missing Coordinator test fixture $fixture."
    install -m "$mode" "$scenario_dir/fixtures/$fixture" "$stage/out/$fixture"
  done
}

case $provider in
  grok)
    if [[ $1 == --artifacts ]]; then
      install_binary "$artifact_dir/grok" grok
    else
      install_binary "${SWARM_GROK_BIN:?Set SWARM_GROK_BIN to a Linux Grok executable.}" grok
    fi
    install_fixtures 644 native-peer-model.ts task-intake-model.ts forge.ts receive-with-lost-ack.ts
    install_fixtures 755 gh ssh grok-launcher-coordinator
    ;;
  pi)
    : "${SWARM_PI_RUNTIME:?Set SWARM_PI_RUNTIME to a Linux Node and Pi runtime directory.}"
    pi_runtime=$(cd "$SWARM_PI_RUNTIME" && pwd -P)
    pi_cli=runtime/node_modules/@earendil-works/pi-coding-agent/dist/cli.js
    [[ -x "$pi_runtime/node" && -r "$pi_runtime/$pi_cli" ]] || fail 'Pi runtime is missing node or the Pi CLI.'
    install_fixtures 644 pi-model.ts pi-question.ts
    install_fixtures 755 pi-launcher
    ;;
  opencode)
    if [[ -n ${SWARM_OPENCODE_BIN:-} ]]; then
      install_binary "$SWARM_OPENCODE_BIN" opencode
    elif [[ $1 == --artifacts ]]; then
      install_binary "$artifact_dir/opencode" opencode
    else
      fail 'Set SWARM_OPENCODE_BIN to a Linux OpenCode executable.'
    fi
    install_fixtures 644 opencode-model.ts task-intake-model.ts
    ;;
esac
if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 || ${SWARM_FIXTURE_TASK_INTAKE:-0} == 1 ||
  ${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0} == 1 || $manual_feedback_recovery == 1 || $stop_receipts == 1 ||
  $dispatch_recovery == 1 || $opencode_peer_route == 1 || $workspace_dispatch == 1 || $workspace_task_intake == 1 ||
  $workspace_coordinator_start_enabled == 1 ]]; then
  install_fixtures 644 daemon-reply-relay.ts
fi
if [[ $dispatch_recovery == 1 || $workspace_review == 1 ]]; then install_fixtures 644 project-dispatch-relay.ts; fi
if [[ $1 == --build ]]; then build_tokn; fi

start_runtime() {
  local network_mode=$1
  shift
  docker run -d --pull never --network "$network_mode" --security-opt=no-new-privileges \
    "$@" \
    --volume "$stage/out:/fixture/out:ro" "$runtime_image" sleep infinity
}

if [[ $transport_mode == ssh ]]; then
  start_swarm_ssh_network
  owner=$(start_runtime "$network" --network-alias "$swarm_ssh_alias")
  client_network=$network
else
  owner_args=(--cap-drop all)
  if [[ $provider == pi ]]; then owner_args+=(--volume "$pi_runtime:/fixture/pi:ro"); fi
  owner=$(start_runtime none "${owner_args[@]}")
  client_network=container:$owner
fi
reviewer=$(start_runtime "$client_network" --cap-drop all)
if [[ $provider == grok ]]; then observer=$(start_runtime "$client_network" --cap-drop all); fi

{
  printf 'mode=%s\nprovider=%s\ncheckout=%s\n' "${1#--}" "$provider" "$(git -C "$repository_root" rev-parse HEAD)"
  printf 'transport=%s\n' "$transport_mode"
  printf 'follow_up_receipts=%s\n' "${SWARM_FIXTURE_FOLLOW_UP_RECEIPTS:-0}"
  printf 'stop_receipts=%s\n' "$stop_receipts"
  printf 'answer_receipts=%s\n' "${SWARM_FIXTURE_ANSWER_RECEIPTS:-0}"
  printf 'interactive_answers=%s\n' "${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0}"
  printf 'task_intake=%s\n' "${SWARM_FIXTURE_TASK_INTAKE:-0}"
  printf 'workspace_task_intake=%s\n' "$workspace_task_intake"
  if [[ $workspace_task_intake == 1 ]]; then
    docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-task-intake'
  fi
  printf 'workspace_coordinator_start=%s\n' "$workspace_coordinator_start_enabled"
  if [[ $workspace_coordinator_start_enabled == 1 ]]; then
    docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-coordinator-start'
  fi
  printf 'workspace_coordinator_conversation=%s\n' "$workspace_coordinator_conversation"
  if [[ $workspace_coordinator_conversation == 1 ]]; then
    docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-coordinator-conversation'
  fi
  printf 'opencode_send_recovery=%s\n' "${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0}"
  printf 'opencode_peer_route=%s\n' "$opencode_peer_route"
  printf 'manual_feedback_recovery=%s\n' "$manual_feedback_recovery"
  if git -C "$repository_root" diff --quiet HEAD; then
    printf 'tracked_changes=false\n'
  else
    printf 'tracked_changes=true\n'
  fi
  docker image inspect --format 'image={{.Id}} architecture={{.Architecture}}' "$runtime_image"
  docker exec "$owner" sh -c 'cd /fixture/out && sha256sum bun tokn-session tokn-coordinator'
  docker exec "$owner" /fixture/out/bun --version
  case $provider in
    grok)
      printf 'merge_case=%s\n' "$merge_case"
      printf 'reported_review_decisions=%s\n' "$reported_review_decisions"
      printf 'verified_integration_close=%s\n' "$verified_integration_close"
      printf 'workspace_integration_close=%s\n' "$workspace_integration_close"
      if [[ $workspace_integration_close == 1 ]]; then
        docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-integration-close'
      fi
      printf 'pinned_review_handoff=%s\n' "$pinned_review_handoff"
      printf 'merge_status=%s\n' "$merge_status_check"
      printf 'merge_revalidation=%s\n' "$merge_revalidation"
      printf 'review_revalidation=%s\n' "$review_revalidation"
      printf 'dispatch_recovery=%s\n' "$dispatch_recovery"
      printf 'ci_inspection=%s\n' "$ci_inspection"
      printf 'workspace_review=%s\n' "$workspace_review"
      if [[ $workspace_review == 1 ]]; then
        docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-review'
      fi
      printf 'workspace_review_actions=%s\n' "$workspace_review_actions"
      if [[ $workspace_review_actions == 1 ]]; then
        docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-review-actions'
      fi
      printf 'workspace_dispatch=%s\n' "$workspace_dispatch"
      if [[ $workspace_dispatch == 1 ]]; then
        docker exec "$owner" sh -c 'cd /fixture/out && sha256sum dashboard-dispatch'
      fi
      printf 'interrupt_active_worker=%s\n' "$interrupt_active_worker"
      printf 'observer_outage=%s\n' "$observer_outage"
      docker exec "$owner" sha256sum /fixture/out/grok
      docker exec "$owner" /fixture/out/grok --version
      ;;
    pi)
      docker exec "$owner" sha256sum /fixture/pi/node "/fixture/pi/$pi_cli"
      docker exec "$owner" /fixture/pi/node --version
      ;;
    opencode) docker exec "$owner" sha256sum /fixture/out/opencode ;;
  esac
} >"$evidence_dir/provenance.txt"

provider_env=(--env PATH=/fixture/out:/usr/bin:/bin
  --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home
  --env GH_CONFIG_DIR=/tmp/synthetic-gh-config --env GH_TOKEN= --env GITHUB_TOKEN=)
for container in "$owner" "$reviewer" "$observer"; do
  [[ -n $container ]] || continue
  docker exec "$container" sh -c '
    set -eu
    umask 077
    mkdir -p /tmp/native-home /tmp/native-workspace /tmp/synthetic-gh-config
    if [ "$1" != grok ]; then exit 0; fi
    mkdir -p /tmp/native-grok/sessions
    cat > /tmp/native-grok/config.toml <<CONFIG
[model.coordinator-fixture]
model = "coordinator-fixture"
name = "coordinator-fixture"
api_key = "disposable-test-key"
base_url = "http://127.0.0.1:7670/v1"
context_window = 32768
CONFIG
  ' sh "$provider"
done

if [[ $provider == grok ]]; then
  provider_env+=(--env GIT_SSH_COMMAND=/fixture/out/ssh --env GIT_SSH_VARIANT=ssh
    --env GROK_HOME=/tmp/native-grok --env GROK_CONFIG_PATH=/tmp/native-grok/config.toml
    --env XAI_API_KEY=disposable-test-key --env TOKN_SESSION_GROK_EXECUTABLE=/fixture/out/grok-launcher-coordinator)
fi

new_id() {
  docker exec "$owner" cat /proc/sys/kernel/random/uuid
}

wait_for() {
  local label=$1 attempts=$2 interval=$3 attempt=0
  shift 3
  until "$@"; do
    attempt=$((attempt + 1))
    if (( attempt >= attempts )); then
      printf '%s did not become ready.\n' "$label" >&2
      return 1
    fi
    sleep "$interval"
  done
}

if [[ $transport_mode == ssh ]]; then
  configure_swarm_ssh_network
fi

project() {
  local container=$1
  shift
  local -a command=(/fixture/out/tokn-coordinator)
  [[ ${SWARM_FIXTURE_PROJECT_TEXT:-} == 1 ]] || command+=(--json)
  command+=(--workspace /tmp/swarm-board --state-dir /tmp/swarm-service
    --tokn-session /fixture/out/tokn-session project --profile "${SWARM_FIXTURE_PROJECT_PROFILE:-/tmp/swarm-profile}")
  if [[ -n ${SWARM_FIXTURE_PROJECT_PORT:-} ]]; then command+=(--port "$SWARM_FIXTURE_PROJECT_PORT"); fi
  if [[ -n ${SWARM_FIXTURE_PROJECT_PID_FILE:-} ]]; then
    command=(sh -eu -c 'printf "%s\n" "$$" >"$1"; shift; exec "$@"' sh "$SWARM_FIXTURE_PROJECT_PID_FILE" "${command[@]}")
  fi
  if [[ -n ${SWARM_FIXTURE_PROJECT_TIMEOUT:-} ]]; then
    command=(timeout "$SWARM_FIXTURE_PROJECT_TIMEOUT" "${command[@]}")
  fi
  docker exec -i \
    "${provider_env[@]}" \
    --env "SWARM_FIXTURE_FORGE_ACTOR=${SWARM_FIXTURE_FORGE_ACTOR:-}" \
    "$container" "${command[@]}" "$@"
}

private_watch_event() {
  local stream=$1 filter=$2
  shift 2
  jq -es "$@" "any(.[]; $filter)" "$stream" >/dev/null 2>&1
}

private_watch_denied() {
  local label=$1 expected=$2
  shift 2
  if SWARM_FIXTURE_PROJECT_TIMEOUT=15 project "$@" </dev/null \
    >"$evidence_dir/$label.jsonl" 2>"$evidence_dir/$label.log"; then
    fail "Expected $label to be rejected."
  fi
  [[ ! -s "$evidence_dir/$label.jsonl" ]] || fail "The rejected watch $label emitted an event."
  grep -Eiq -- "$expected" "$evidence_dir/$label.log"
}

private_watch_recovered() {
  local stream=$1 checkpoint=$2 disconnected=$3 receipt=$4
  jq -es --argjson checkpoint "$checkpoint" --arg event "$disconnected" --argjson exact "$receipt" '
    .[$checkpoint:] | (map(.type) | index($event)) as $offset |
    $offset != null and any(.[$offset + 1:][];
      .type == "snapshot" and (.receipt | {request_id, session_id, session_key}) == $exact)
  ' "$stream" >/dev/null 2>&1
}

serve() {
  docker exec -d "$owner" sh -c '
    echo "$$" > /tmp/swarm-server-pid
    exec /fixture/out/tokn-coordinator --workspace /tmp/swarm-board --state-dir /tmp/swarm-service project serve >> /tmp/synthetic-project-server.log 2>&1
  '
  wait_for 'The isolated project host' 40 0.25 project "$owner" status >/dev/null 2>&1 ||
    fail 'The isolated project host did not accept the owner profile.'
}

stop_project() {
  docker exec "$owner" sh -c '
    set -eu
    file=/tmp/swarm-server-pid
    test -f "$file" || exit 0
    read -r pid < "$file"
    case "$pid" in ""|*[!0-9]*|0|1) exit 1 ;; esac
    if kill -0 "$pid" 2>/dev/null; then
      kill "$pid"
    fi
    attempts=0
    while kill -0 "$pid" 2>/dev/null && ! grep -qs "^State:.*Z" "/proc/$pid/status"; do
      attempts=$((attempts + 1))
      test "$attempts" -lt 40 || exit 1
      sleep 0.25
    done
    rm -f "$file"
  '
}

invite() {
  local name=$1 target=$2 profile=${3:-/tmp/swarm-profile} invitation=/tmp/swarm-invite-$1
  project "$owner" invite "$name" --out "$invitation" >/dev/null
  docker exec "$owner" tar -C /tmp -cf - "swarm-invite-$name" | docker exec -i "$target" tar -C /tmp -xf -
  SWARM_FIXTURE_PROJECT_PROFILE=$profile project "$target" join --invite "$invitation" >/dev/null
}

transcript() {
  docker exec "$1" /fixture/out/tokn-session show --source grok --session-dir /tmp/native-grok/sessions --format jsonl "$2"
}

model_counts() {
  docker exec "$owner" /fixture/out/bun -e 'const response = await fetch("http://127.0.0.1:7670/counts"); if (!response.ok) process.exit(1); console.log(await response.text());'
}

if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 || ${SWARM_FIXTURE_TASK_INTAKE:-0} == 1 ||
  ${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0} == 1 || $manual_feedback_recovery == 1 || $stop_receipts == 1 ||
  $dispatch_recovery == 1 || $opencode_peer_route == 1 || $workspace_dispatch == 1 || $workspace_task_intake == 1 ||
  $workspace_coordinator_start_enabled == 1 ]]; then
  source "$scenario_dir/daemon-reply-relay.sh"
fi
if [[ ${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0} == 1 ]]; then
  source "$scenario_dir/opencode-send-recovery.sh"
fi
if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 ]]; then
  source "$scenario_dir/answer-receipts.sh"
fi
if [[ ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} == 1 ]]; then
  source "$scenario_dir/interactive-answers.sh"
fi
if [[ ${SWARM_FIXTURE_TASK_INTAKE:-0} == 1 || $workspace_task_intake == 1 ]]; then
  source "$scenario_dir/task-intake.sh"
fi
if [[ $workspace_task_intake == 1 ]]; then
  source "$scenario_dir/workspace-task-intake.sh"
fi
if [[ $workspace_coordinator_start_enabled == 1 ]]; then
  source "$scenario_dir/workspace-coordinator-start.sh"
fi
if [[ $workspace_coordinator_conversation == 1 ]]; then
  source "$scenario_dir/workspace-coordinator-conversation.sh"
fi
if [[ $provider == grok ]]; then
  docker exec -d "$owner" sh -c 'exec /fixture/out/bun /fixture/out/native-peer-model.ts > /tmp/model.log 2>&1'
  wait_for 'The synthetic local model' 40 0.25 model_counts >/dev/null 2>&1 ||
    fail 'The synthetic model did not start. Verify that Bun matches the runtime architecture.'

  source "$scenario_dir/coordination.sh"
  if [[ $transport_mode == ssh ]]; then
    record_swarm_ssh_participants export-a
  fi
  if [[ ${SWARM_FIXTURE_TASK_INTAKE:-0} == 1 ]]; then
    run_task_intake "$reviewer" "$reviewer_native"
  fi
  if [[ $workspace_task_intake == 1 ]]; then
    run_workspace_task_intake "$reviewer" "$reviewer_native"
  fi
  source "$scenario_dir/recipient-handoff.sh"
  run_recipient_handoff
  if [[ $dispatch_recovery == 1 ]]; then
    source "$scenario_dir/dispatch-recovery.sh"
    run_dispatch_recovery
  fi
  if [[ $workspace_dispatch == 1 ]]; then
    source "$scenario_dir/workspace-dispatch.sh"
    run_workspace_dispatch
  fi
  if [[ $stop_receipts == 1 ]]; then
    source "$scenario_dir/stop-receipts.sh"
    run_stop_receipts
  fi
  source "$scenario_dir/review.sh"
  run_swarm_review
else
  source "$scenario_dir/providers/$provider.sh"
  source "$scenario_dir/direct-dispatch.sh"
  if [[ $provider == opencode ]]; then
    if [[ $opencode_peer_route == 1 ]]; then
      source "$scenario_dir/peer-routing.sh"
      source "$scenario_dir/opencode-peer-route.sh"
    fi
    source "$scenario_dir/opencode-coordination.sh"
    run_opencode_coordination
  fi
fi
if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 ]]; then
  if [[ $provider == grok ]]; then
    verify_worker_answers_after_restart "$reviewer" "$evidence_dir/recipient-handoff-permission"
  else
    verify_worker_answers_after_restart "$owner" "$evidence_dir/opencode-question"
  fi
fi
if [[ $stop_receipts == 1 ]]; then
  restart_stop_receipt_daemon
fi
printf 'Coordinator Docker %s acceptance passed. Logs and results are in %s\n' "$provider" "$evidence_dir"
