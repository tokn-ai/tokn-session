#!/usr/bin/env bash
# Run the Windows transport against a disposable Linux supervisor from WSL.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${WSL_DISTRO_NAME:?Run this test inside WSL with Windows interop enabled}"
cli="$(realpath "${1:-target/debug/tokn-session}")"
if [[ ! -x "$cli" ]]; then
  echo "Build tokn-session-cli first or pass the Linux binary as the first argument." >&2
  exit 1
fi

home="$(mktemp -d /tmp/tokn-wsl-test-XXXXXXXXXX)"
cleanup() {
  HOME="$home" "$cli" daemon stop
  rm -rf -- "$home"
}
trap cleanup EXIT
sessions="$home/.codex/sessions/2026/06/04"
mkdir -p "$home/.local/bin" "$sessions"
ln -s "$cli" "$home/.local/bin/tokn-session"
cp crates/codex/fixtures/basic_session.jsonl "$sessions/"

export TOKN_TEST_WSL_HOME="$home" TOKN_TEST_WSL_DISTRIBUTION="$WSL_DISTRO_NAME"
export WSLENV="TOKN_TEST_WSL_HOME/w:TOKN_TEST_WSL_DISTRIBUTION/w"
cargo test --locked --target x86_64-pc-windows-gnu -p tokn-viewer-connection --lib \
  -- --include-ignored wsl::tests --test-threads=1
