#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
  cat <<'USAGE'
Usage: scripts/build-sdk-test-artifacts.sh <linux-target> <new-artifacts-dir>

Builds the SDK acceptance executables on this host using Cargo. Cross builds
use cargo-zigbuild and require Zig and the Rust standard library for the
target. Use CARGO_NET_OFFLINE=true for a build from a populated local cache.
Pass the output directory to test-sdk-docker.sh as TOKN_SDK_ARTIFACTS_DIR.
USAGE
  exit 0
fi
if [[ $# != 2 ]]; then
  printf 'Expected a Linux target and a new artifacts directory. See --help.\n' >&2
  exit 2
fi
target=$1
case "$target" in
  aarch64-unknown-linux-gnu|aarch64-unknown-linux-gnu.*|aarch64-unknown-linux-musl|\
  x86_64-unknown-linux-gnu|x86_64-unknown-linux-gnu.*|x86_64-unknown-linux-musl) ;;
  *) printf 'Unsupported SDK acceptance target %s.\n' "$target" >&2; exit 2 ;;
esac

command -v jq >/dev/null
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
output=$2
mkdir -p -- "$(dirname "$output")"
output=$(cd "$(dirname "$output")" && pwd -P)/$(basename "$output")
# Reserve a new directory so two invocations cannot publish into the same one.
mkdir -- "$output"
build_log="$output/build.jsonl"

host=$(rustc -vV | sed -n 's/^host: //p')
build=(cargo build)
if [[ "$target" != "$host" ]]; then
  build=(cargo zigbuild)
fi
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target/sdk-docker/cross"}
export CARGO_PROFILE_DEV_DEBUG=${CARGO_PROFILE_DEV_DEBUG:-0}
export CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}

cd "$root"
tests=(sdk_opencode sdk_grok_mcp sdk_codex sdk_zcode)
test_args=()
for test_name in "${tests[@]}"; do
  test_args+=(--test "$test_name")
done
if ! "${build[@]}" --target "$target" --locked \
    -p tokn-session-cli --bin tokn-session -p tokn-interaction-tests "${test_args[@]}" \
    --message-format=json-render-diagnostics > "$build_log"; then
  jq -r 'select(.reason == "compiler-message") | .message.rendered // empty' "$build_log" >&2
  printf 'Build diagnostics saved in %s.\n' "$build_log" >&2
  exit 1
fi

executables=(tokn-session "${tests[@]}")
staging="$output/.executables"
mkdir -- "$staging"
for executable in "${executables[@]}"; do
  source=$(jq -ser --arg name "$executable" '
    map(select(.reason == "compiler-artifact" and .target.name == $name and .executable != null))
    | unique_by(.executable)
    | if length == 1 then .[0].executable else error("Expected one executable for " + $name) end
  ' "$build_log")
  install -m 755 "$source" "$staging/$executable"
done
for executable in "${executables[@]}"; do
  mv -- "$staging/$executable" "$output/$executable"
done
rmdir -- "$staging"
printf 'SDK acceptance executables for %s are ready in %s.\n' "$target" "$output"
