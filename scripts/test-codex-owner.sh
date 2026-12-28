#!/usr/bin/env bash
# Exercise the installed native Codex CLI with disposable homes and a local model.
set -euo pipefail
umask 077

codex=${TOKN_SESSION_CODEX_EXECUTABLE:-$(command -v codex || true)}
if [[ "$codex" != /* || ! -x "$codex" ]]; then
  echo 'Set TOKN_SESSION_CODEX_EXECUTABLE to the absolute path of a native Codex CLI.' >&2
  exit 2
fi
command -v jq >/dev/null
cd "$(dirname "$0")/.."
artifacts=$(cargo build --locked -p tokn-session-cli --bin tokn-session \
  -p tokn-interaction-tests --test sdk_codex --message-format=json-render-diagnostics |
  jq -s 'map(select(.reason == "compiler-artifact" and .executable != null) |
    {key: .target.name, value: .executable}) | from_entries')
cli=$(jq -er '."tokn-session"' <<<"$artifacts")
suite=$(jq -er '.sdk_codex' <<<"$artifacts")
host=${TOKN_TEST_DESKTOP:-$cli}
if [[ "$host" != /* || ! -x "$host" ]]; then
  echo 'TOKN_TEST_DESKTOP must point to the absolute path of the packaged executable.' >&2
  exit 2
fi

run_case() (
  local test=$1 root
  "$suite" --ignored --list | grep -Fx "$test: test"
  root=$(mktemp -d)
  cd "$root"
  root=$(pwd -P)
  mkdir home codex data config state cache tmp
  local -a isolated=(env -i PATH="$(getconf PATH)" HOME="$root/home" CODEX_HOME="$root/codex"
    XDG_DATA_HOME="$root/data" XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state"
    XDG_CACHE_HOME="$root/cache" TMPDIR="$root/tmp" TOKN_SDK_TEST_ROOT="$root"
    TOKN_SDK_TEST_CLI="$cli" TOKN_TEST_DESKTOP="$host" TOKN_SESSION_CODEX_EXECUTABLE="$codex")
  cleanup() {
    "${isolated[@]}" "$cli" daemon stop >/dev/null 2>&1 || true
    cd ..
    rm -rf -- "$root"
  }
  trap cleanup EXIT
  "${isolated[@]}" "$codex" --version
  "${isolated[@]}" "$suite" --ignored --exact "$test" --nocapture
)

run_case shared_owner::cli_queues_and_rejoins_a_daemon_created_thread
run_case shared_owner::daemon_rejoins_and_steers_a_cli_created_thread
run_case external_writer::sdk_queues_once_while_an_external_codex_writer_owns_the_thread
