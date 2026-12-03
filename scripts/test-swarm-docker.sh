#!/usr/bin/env bash
# Run the native Swarm acceptance fixtures in account-free Linux containers.
set -Eeuo pipefail
umask 077

usage() {
  cat <<'USAGE'
Usage: scripts/test-swarm-docker.sh --artifacts DIRECTORY
       scripts/test-swarm-docker.sh --build

Artifact mode expects Linux bun, grok, tokn-session, and tokn-swarm executables
in DIRECTORY. Build mode takes Linux SWARM_BUN_BIN and SWARM_GROK_BIN paths
and builds Tokn from the current tracked checkout in a fresh Docker container.
The builder downloads locked dependencies and receives no account credentials.
Set SWARM_CARGO_VENDOR to a Cargo vendor directory with its generated
config.toml for an offline build.

The Docker host needs jq and a cached rust:1.99.0-trixie image. The image can be
overridden with SWARM_RUNTIME_IMAGE or SWARM_BUILDER_IMAGE. Runtime containers
share only an isolated loopback network. Evidence stays under target/swarm-docker.
USAGE
}

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

case "${1:-}" in
  --help|-h) usage; exit 0 ;;
  --artifacts)
    [[ $# == 2 && -d "$2" ]] || fail 'Provide a directory of Linux executables after --artifacts.'
    artifact_dir=$(cd "$2" && pwd -P)
    ;;
  --build)
    [[ $# == 1 ]] || fail '--build takes no arguments.'
    : "${SWARM_BUN_BIN:?Set SWARM_BUN_BIN to a Linux Bun executable.}"
    : "${SWARM_GROK_BIN:?Set SWARM_GROK_BIN to a Linux Grok executable.}"
    ;;
  *) usage >&2; exit 2 ;;
esac

repository_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
scenario_dir=$repository_root/scripts/swarm
runtime_image=${SWARM_RUNTIME_IMAGE:-docker.io/library/rust:1.99.0-trixie}
builder_image=${SWARM_BUILDER_IMAGE:-$runtime_image}
command -v docker >/dev/null || fail 'Install Docker before running acceptance.'
command -v jq >/dev/null || fail 'Install jq on the Docker host before running acceptance.'

[[ -r "$scenario_dir/coordination.sh" && -r "$scenario_dir/review.sh" ]] ||
  fail 'The checkout is missing its Swarm coordination or review scenario.'
docker image inspect "$runtime_image" >/dev/null 2>&1 ||
  fail "Runtime image is not cached. Pull $runtime_image before running acceptance."
mkdir -p "$repository_root/target/swarm-docker"
evidence_dir=$(mktemp -d "$repository_root/target/swarm-docker/acceptance.XXXXXX")
stage=$(mktemp -d "${TMPDIR:-/tmp}/tokn-swarm-docker.XXXXXX")
stage=$(cd "$stage" && pwd -P)
mkdir "$stage/out"

owner=
reviewer=
observer=
builder=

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
    collect_log "$owner" /tmp/synthetic-project-server.log project.log
    collect_log "$owner" /tmp/swarm-forge.log forge.log
    collect_log "$owner" /tmp/swarm-publish-transport.log git-transport.log
    if [[ -f "$stage/build.log" ]]; then tail -c 32768 "$stage/build.log" >"$evidence_dir/build.log"; fi
    if [[ -f "$stage/assertions.log" ]]; then tail -n 10 "$stage/assertions.log" >&2; fi
    printf 'Swarm Docker acceptance failed. Evidence is in %s\n' "$evidence_dir" >&2
  fi
  for container in "$observer" "$reviewer" "$owner" "$builder"; do
    [[ -z $container ]] || docker rm -f "$container" >/dev/null 2>&1
  done
  rm -rf -- "$stage"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'printf "Swarm assertion failed at %s:%s\n" "${BASH_SOURCE[0]##*/}" "$LINENO" >> "$stage/assertions.log"' ERR

install_binary() {
  local input=$1 name=$2
  [[ -f $input && -x $input ]] || fail "Missing executable $name in the supplied Linux artifacts."
  install -m 755 "$input" "$stage/out/$name"
}

build_tokn() {
  local vendor
  local docker_args=(--pull never --cap-drop all --security-opt=no-new-privileges)
  local cargo_args=(build --locked --jobs 4 -p tokn-session-cli -p tokn-swarm)
  docker image inspect "$builder_image" >/dev/null 2>&1 ||
    fail "Builder image is not cached. Pull $builder_image or supply --artifacts."
  mkdir "$stage/source" "$stage/build"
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
    --volume "$stage/source:/fixture/source:ro" --volume "$stage/build:/fixture/build:rw" \
    --workdir /fixture/source \
    --env HOME=/tmp/swarm-builder-home --env CARGO_HOME=/tmp/swarm-cargo-home \
    --env CARGO_TARGET_DIR=/fixture/build --env CARGO_PROFILE_DEV_DEBUG=0 --env GIT_CONFIG_NOSYSTEM=1 \
    --env GIT_CONFIG_GLOBAL=/dev/null --env GIT_TERMINAL_PROMPT=0 \
    --env HTTP_PROXY= --env HTTPS_PROXY= --env ALL_PROXY= \
    --env http_proxy= --env https_proxy= --env all_proxy= \
    "$builder_image" sleep infinity)
  docker exec "$builder" cargo "${cargo_args[@]}" 2>&1 | tee "$stage/build.log"
  install_binary "$stage/build/debug/tokn-session" tokn-session
  install_binary "$stage/build/debug/tokn-swarm" tokn-swarm
  docker rm -f "$builder" >/dev/null
  builder=
}

if [[ $1 == --artifacts ]]; then
  for binary in bun grok tokn-session tokn-swarm; do
    install_binary "$artifact_dir/$binary" "$binary"
  done
else
  install_binary "$SWARM_BUN_BIN" bun
  install_binary "$SWARM_GROK_BIN" grok
  build_tokn
fi

for fixture in native-peer-model.ts forge.ts receive-with-lost-ack.ts; do
  [[ -f "$scenario_dir/fixtures/$fixture" ]] || fail "Missing Swarm test fixture $fixture."
  install -m 644 "$scenario_dir/fixtures/$fixture" "$stage/out/$fixture"
done
for fixture in gh ssh grok-launcher-coordinator; do
  [[ -f "$scenario_dir/fixtures/$fixture" ]] || fail "Missing Swarm test fixture $fixture."
  install -m 755 "$scenario_dir/fixtures/$fixture" "$stage/out/$fixture"
done

start_runtime() {
  docker run -d --pull never --network "$1" --cap-drop all --security-opt=no-new-privileges \
    --volume "$stage/out:/fixture/out:ro" "$runtime_image" sleep infinity
}

owner=$(start_runtime none)
reviewer=$(start_runtime "container:$owner")
observer=$(start_runtime "container:$owner")

{
  printf 'mode=%s\ncheckout=%s\n' "${1#--}" "$(git -C "$repository_root" rev-parse HEAD)"
  if git -C "$repository_root" diff --quiet HEAD; then
    printf 'tracked_changes=false\n'
  else
    printf 'tracked_changes=true\n'
  fi
  docker image inspect --format 'image={{.Id}} architecture={{.Architecture}}' "$runtime_image"
  docker exec "$owner" sh -c 'cd /fixture/out && sha256sum bun grok tokn-session tokn-swarm'
  docker exec "$owner" /fixture/out/bun --version
  docker exec "$owner" /fixture/out/grok --version
} >"$evidence_dir/provenance.txt"

for container in "$owner" "$reviewer" "$observer"; do
  docker exec "$container" sh -c '
    set -eu
    umask 077
    mkdir -p /tmp/native-home /tmp/native-workspace /tmp/native-grok/sessions /tmp/synthetic-gh-config
    cat > /tmp/native-grok/config.toml <<CONFIG
[model.coordinator-fixture]
model = "coordinator-fixture"
name = "coordinator-fixture"
api_key = "disposable-test-key"
base_url = "http://127.0.0.1:7670/v1"
context_window = 32768
CONFIG
  '
done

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

project() {
  local container=$1
  shift
  docker exec -i \
    --env PATH=/fixture/out:/usr/bin:/bin \
    --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home \
    --env GH_CONFIG_DIR=/tmp/synthetic-gh-config --env GH_TOKEN= --env GITHUB_TOKEN= \
    --env "SWARM_FIXTURE_FORGE_ACTOR=${SWARM_FIXTURE_FORGE_ACTOR:-}" \
    --env GIT_SSH_COMMAND=/fixture/out/ssh --env GIT_SSH_VARIANT=ssh \
    --env GROK_HOME=/tmp/native-grok --env GROK_CONFIG_PATH=/tmp/native-grok/config.toml \
    --env XAI_API_KEY=disposable-test-key --env TOKN_SESSION_GROK_EXECUTABLE=/fixture/out/grok-launcher-coordinator \
    "$container" /fixture/out/tokn-swarm --json --workspace /tmp/swarm-board --state-dir /tmp/swarm-service \
    --tokn-session /fixture/out/tokn-session project --profile /tmp/swarm-profile "$@"
}

serve() {
  docker exec -d "$owner" sh -c '
    echo "$$" > /tmp/swarm-server-pid
    exec /fixture/out/tokn-swarm --workspace /tmp/swarm-board --state-dir /tmp/swarm-service project serve >> /tmp/synthetic-project-server.log 2>&1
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
  local name=$1 target=$2 invitation=/tmp/swarm-invite-$1
  project "$owner" invite "$name" --out "$invitation" >/dev/null
  docker exec "$owner" tar -C /tmp -cf - "swarm-invite-$name" | docker exec -i "$target" tar -C /tmp -xf -
  project "$target" join --invite "$invitation" >/dev/null
}

transcript() {
  docker exec "$1" /fixture/out/tokn-session show --source grok --session-dir /tmp/native-grok/sessions --format jsonl "$2"
}

model_counts() {
  docker exec "$owner" /fixture/out/bun -e 'const response = await fetch("http://127.0.0.1:7670/counts"); if (!response.ok) process.exit(1); console.log(await response.text());'
}

docker exec -d "$owner" sh -c 'exec /fixture/out/bun /fixture/out/native-peer-model.ts > /tmp/model.log 2>&1'
wait_for 'The synthetic local model' 40 0.25 model_counts >/dev/null 2>&1 ||
  fail 'The synthetic model did not start. Verify that Bun matches the runtime architecture.'

source "$scenario_dir/coordination.sh"
source "$scenario_dir/review.sh"
run_swarm_review
printf 'Swarm Docker acceptance passed. Evidence is in %s\n' "$evidence_dir"
