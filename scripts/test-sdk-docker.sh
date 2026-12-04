#!/usr/bin/env bash
# Exercise a real agent through the public SDK without credentials or egress.
set -euo pipefail
umask 077

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
  cat <<'USAGE'
Usage: TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode scripts/test-sdk-docker.sh

Requires OpenCode 2.3.2 for the cached builder image's architecture, jq, and
Docker. Prepull docker.io/library/rust:1.99.0-trixie or set SDK_DOCKER_IMAGE.
Set both TOKN_SDK_GROK_BIN and TOKN_SDK_BUN_BIN to matching Linux executables
to also test Grok Build 1.0.96 and Bun 1.3.13.
Set SDK_DOCKER_ENGINE=podman to use Podman.
Set SDK_CARGO_VENDOR to an existing Cargo vendor directory with config.toml
for an offline build. The actual test always runs with networking disabled.
Set SDK_DOCKER_BUILD_VOLUME to reuse a dedicated local container volume.
USAGE
  exit 0
fi
[[ $# == 0 ]] || { echo 'Use --help for supported options.' >&2; exit 2; }
: "${TOKN_SDK_OPENCODE_BIN:?Set TOKN_SDK_OPENCODE_BIN to an OpenCode Linux executable}"
grok_bin=${TOKN_SDK_GROK_BIN:-}
bun_bin=${TOKN_SDK_BUN_BIN:-}
if [[ -n "$grok_bin$bun_bin" && ( -z "$grok_bin" || -z "$bun_bin" ) ]]; then
  echo 'Set both TOKN_SDK_GROK_BIN and TOKN_SDK_BUN_BIN to enable the Grok fixture.' >&2
  exit 2
fi
engine=${SDK_DOCKER_ENGINE:-docker}
image=${SDK_DOCKER_IMAGE:-docker.io/library/rust:1.99.0-trixie}
command -v "$engine" >/dev/null
command -v jq >/dev/null
"$engine" image inspect "$image" >/dev/null
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
source_dir=$(mktemp -d "${TMPDIR:-/tmp}/tokn-sdk-source.XXXXXXXX")
source_dir=$(cd "$source_dir" && pwd -P)
mkdir -p "$root/target/sdk-docker" "$source_dir/checkout"
evidence_dir=$(mktemp -d "$root/target/sdk-docker/acceptance.XXXXXXXX")
printf 'checkout base %s\n' "$(git -C "$root" rev-parse HEAD)" > "$evidence_dir/provenance.txt"
temporary_volume=

cleanup() {
  local result=$?
  set +e
  if [[ -n "$temporary_volume" ]]; then
    "$engine" volume rm "$temporary_volume" >/dev/null
  fi
  rm -rf -- "$source_dir"
  if (( result != 0 )); then printf 'SDK Docker evidence: %s\n' "$evidence_dir" >&2; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Copy the checkout's tracked files and the SDK harness under development. Do
# not mount .git, ignored local configuration, or an operator's real home.
(
  cd "$root"
  {
    git ls-files --cached -z
    git ls-files --others --exclude-standard -z -- crates/sdk \
      crates/interaction-tests/tests/sdk_opencode.rs crates/interaction-tests/tests/sdk_opencode/ \
      crates/interaction-tests/tests/sdk_grok_mcp.rs
  } | tar --null --no-recursion -cf - -T -
) | tar -xf - -C "$source_dir/checkout"
# Cargo sees each snapshot at /checkout. Fresh workspace mtimes invalidate
# stale artifacts in an explicitly reused build volume.
find "$source_dir/checkout" -type f -exec touch {} +
install -m 755 "$TOKN_SDK_OPENCODE_BIN" "$source_dir/opencode"
test_targets=(--test sdk_opencode)
fixture_mounts=(--volume "$source_dir/opencode:/fixtures/opencode:ro")
if [[ -n "$grok_bin" ]]; then
  install -m 755 "$grok_bin" "$source_dir/grok"
  install -m 755 "$bun_bin" "$source_dir/bun"
  test_targets+=(--test sdk_grok_mcp)
  fixture_mounts+=(--volume "$source_dir/grok:/fixtures/grok:ro" --volume "$source_dir/bun:/fixtures/bun:ro")
fi

volume=${SDK_DOCKER_BUILD_VOLUME:-}
if [[ -z "$volume" ]]; then
  temporary_volume=$("$engine" volume create)
  volume=$temporary_volume
fi
common=(--rm --pull never --cap-drop ALL --security-opt=no-new-privileges
  --volume "$source_dir/checkout:/checkout:ro"
  --volume "$volume:/build"
  --workdir /checkout
  --env CARGO_TARGET_DIR=/build/target
  --env CARGO_HOME=/build/cargo
  --env CARGO_PROFILE_DEV_DEBUG=0
  --env CARGO_PROFILE_TEST_DEBUG=0
  --env CARGO_INCREMENTAL=0)
build=()
cargo_args=(--locked --jobs "${SDK_DOCKER_JOBS:-5}")
if [[ -n ${SDK_CARGO_VENDOR:-} ]]; then
  vendor=$(cd "$SDK_CARGO_VENDOR" && pwd -P)
  [[ -r "$vendor/config.toml" ]] || { echo 'SDK_CARGO_VENDOR needs config.toml.' >&2; exit 2; }
  build+=(--network none --volume "$vendor:/vendor:ro")
  cargo_args+=(--offline --config /vendor/config.toml --config 'source.vendored-sources.directory="/vendor"')
fi

"$engine" run "${common[@]}" ${build[@]+"${build[@]}"} "$image" \
  cargo build "${cargo_args[@]}" -p tokn-session-cli 2>&1 | tee "$evidence_dir/build.log"
"$engine" run "${common[@]}" ${build[@]+"${build[@]}"} "$image" \
  cargo test "${cargo_args[@]}" -p tokn-interaction-tests "${test_targets[@]}" --no-run --message-format json \
  > "$source_dir/test-build.jsonl" 2> >(tee "$evidence_dir/test-build.log" >&2)
test_suite() {
  local result
  result=$(jq -er --arg target "$1" \
    'select(.reason == "compiler-artifact" and .target.name == $target and .executable != null).executable' \
    "$source_dir/test-build.jsonl") || return 1
  [[ "$result" == /build/target/* && "$result" != *$'\n'* ]] || return 1
  printf '%s\n' "$result"
}
opencode_test=$(test_suite sdk_opencode)
grok_test=
if [[ -n "$grok_bin" ]]; then grok_test=$(test_suite sdk_grok_mcp); fi

"$engine" run "${common[@]}" --init --network none "${fixture_mounts[@]}" \
  --env TOKN_SDK_TEST_CLI=/build/target/debug/tokn-session \
  "$image" sh -eu -c '
    suite=$1
    unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
    # Keep native executable paging off the host bind mount during the
    # adapters’ startup deadlines, especially on Docker Desktop and Podman VM.
    binaries=$(mktemp -d)
    install -m 755 /fixtures/opencode "$binaries/opencode"
    export TOKN_SESSION_OPENCODE_EXECUTABLE="$binaries/opencode"
    export OPENCODE_DISABLE_CHANNEL_DB=1 OPENCODE_DISABLE_MODELS_FETCH=1 OPENCODE_DISABLE_DEFAULT_PLUGINS=1
    export OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_EMBEDDED_WEB_UI=1 OPENCODE_DISABLE_EXTERNAL_SKILLS=1
    export OPENCODE_DISABLE_LSP_DOWNLOAD=1 OPENCODE_EXPERIMENTAL_DISABLE_FILEWATCHER=1
    export OPENCODE_DISABLE_FFF=1 OPENCODE_DISABLE_FILEWATCHER=1 OPENCODE_DISABLE_CLAUDE_CODE=1
    version=$("$TOKN_SESSION_OPENCODE_EXECUTABLE" --version)
    case "$version" in
      2.3.2|"opencode v2.3.2") printf "Testing %s\n" "$version" ;;
      *) printf "Expected OpenCode 2.3.2, got %s\n" "$version" >&2; exit 1 ;;
    esac
    run_case() (
      fixture=$(mktemp -d) || exit
      export TOKN_SDK_TEST_ROOT="$fixture" HOME="$fixture/home"
      export XDG_DATA_HOME="$fixture/data" XDG_CONFIG_HOME="$fixture/config"
      export XDG_STATE_HOME="$fixture/state" XDG_CACHE_HOME="$fixture/cache"
      export OPENCODE_TEST_HOME="$HOME" OPENCODE_CONFIG="$fixture/opencode.json"
      export OPENCODE_MODELS_PATH="$fixture/models.json"
      export GROK_HOME="$fixture/grok"
      mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" || exit
      trap "\$TOKN_SDK_TEST_CLI daemon stop" EXIT
      "$suite" --ignored --list | grep -Fx "$1: test" >/dev/null || exit
      "$suite" --ignored --exact "$1" --nocapture
    )
    result=0
    run_case sdk_recovers_questions_permissions_and_turns_in_the_original_session || result=1
    run_case extensions::sdk_applies_opencode_extensions_to_a_managed_runtime || result=1
    if [ -n "$2" ]; then
      suite=$2
      install -m 755 /fixtures/grok "$binaries/grok"
      install -m 755 /fixtures/bun "$binaries/bun"
      version=$("$binaries/grok" --version)
      case "$version" in
        "grok 1.0.96"|"grok 1.0.96 ("*")") printf "Testing %s\n" "$version" ;;
        *) printf "Expected Grok Build 1.0.96, got %s\n" "$version" >&2; exit 1 ;;
      esac
      test "$("$binaries/bun" --version)" = 1.3.13
      export TOKN_SESSION_GROK_EXECUTABLE="$binaries/grok" TOKN_SDK_TEST_BUN="$binaries/bun"
      export GROK_CLAUDE_MCPS_ENABLED=false GROK_CURSOR_MCPS_ENABLED=false GROK_CODEX_MCPS_ENABLED=false
      export GROK_MANAGED_MCPS_ENABLED=false GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED=false GROK_TELEMETRY_ENABLED=false
      run_case sdk_replaces_mcp_tools_in_one_grok_session || result=1
    fi
    exit "$result"
  ' sh "$opencode_test" "$grok_test" 2>&1 | tee "$evidence_dir/acceptance.log"
printf 'SDK Docker acceptance passed. Evidence: %s\n' "$evidence_dir"
