#!/usr/bin/env bash
# Exercise a real agent through the public SDK without credentials or egress.
set -euo pipefail
umask 077

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
  cat <<'USAGE'
Usage: TOKN_SDK_ARTIFACTS_DIR=/path/to/linux/sdk-artifacts \
       TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode scripts/test-sdk-docker.sh

Supply prebuilt Linux tokn-session and sdk_opencode executables in
TOKN_SDK_ARTIFACTS_DIR. Include sdk_grok_mcp, sdk_codex, and sdk_zcode for
each optional provider enabled below. See the interaction-tests README
for native host builds and cargo zigbuild.

Requires OpenCode 2.3.2 for the cached test image's architecture and Docker.
Prepull docker.io/library/rust:1.99.0-trixie or set SDK_DOCKER_IMAGE.
Set both TOKN_SDK_GROK_BIN and TOKN_SDK_BUN_BIN to matching Linux executables
to also test Grok Build 1.0.96 and Bun 1.3.13.
Set TOKN_SDK_CODEX_PACKAGE to the official Codex 0.163.0-alpha.11
Linux musl package tarball for the test architecture (ARM64 or AMD64).
Set TOKN_SDK_ZCODE_PACKAGE to a trusted ZCode CLI 0.18.0 Linux ARM64 tarball
with bin/node (24.14.0) and agent/zcode.cjs. See the interaction-tests README.
Set SDK_DOCKER_ENGINE=podman to use Podman.
The runner stages read-only executables and runs with networking disabled.
USAGE
  exit 0
fi
[[ $# == 0 ]] || { echo 'Use --help for supported options.' >&2; exit 2; }
: "${TOKN_SDK_ARTIFACTS_DIR:?Set TOKN_SDK_ARTIFACTS_DIR to the prebuilt Linux SDK executables directory}"
: "${TOKN_SDK_OPENCODE_BIN:?Set TOKN_SDK_OPENCODE_BIN to an OpenCode Linux executable}"
grok_bin=${TOKN_SDK_GROK_BIN:-}
bun_bin=${TOKN_SDK_BUN_BIN:-}
codex_package=${TOKN_SDK_CODEX_PACKAGE:-}
zcode_package=${TOKN_SDK_ZCODE_PACKAGE:-}
if [[ -n "$grok_bin$bun_bin" && ( -z "$grok_bin" || -z "$bun_bin" ) ]]; then
  echo 'Set both TOKN_SDK_GROK_BIN and TOKN_SDK_BUN_BIN to enable the Grok fixture.' >&2
  exit 2
fi
engine=${SDK_DOCKER_ENGINE:-docker}
image=${SDK_DOCKER_IMAGE:-docker.io/library/rust:1.99.0-trixie}
command -v "$engine" >/dev/null
read -r image_id image_platform <<< "$("$engine" image inspect --format '{{.Id}} {{.Os}}/{{.Architecture}}' "$image")"
[[ -n "$image_id" ]]
case "$image_platform" in
  linux/arm64) elf_machine=b7 ;;
  linux/amd64) elf_machine=3e ;;
  *) printf 'Expected a Linux ARM64 or AMD64 test image, got %s.\n' "$image_platform" >&2; exit 2 ;;
esac
if command -v sha256sum >/dev/null; then
  hash_command=(sha256sum)
else
  hash_command=(shasum -a 256)
fi
digest() {
  local result
  result=$("${hash_command[@]}" < "$1")
  printf '%s\n' "${result%% *}"
}
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
source_dir=$(mktemp -d "${TMPDIR:-/tmp}/tokn-sdk-source.XXXXXXXX")
source_dir=$(cd "$source_dir" && pwd -P)
mkdir -p "$root/target/sdk-docker"
evidence_dir=$(mktemp -d "$root/target/sdk-docker/acceptance.XXXXXXXX")

cleanup() {
  local result=$?
  set +e
  rm -rf -- "$source_dir"
  if (( result != 0 )); then printf 'SDK Docker evidence: %s\n' "$evidence_dir" >&2; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'test_image %s\ntest_image_id %s\ntest_platform %s\n' \
  "$image" "$image_id" "$image_platform" > "$evidence_dir/provenance.txt"

mkdir "$source_dir/artifacts"
stage_executable() {
  local name=$1
  local staged="$source_dir/artifacts/$name"
  local -a elf_header
  install -m 755 "$TOKN_SDK_ARTIFACTS_DIR/$name" "$staged"
  # The first bytes identify ELF64 little-endian. e_machine is at offset 18.
  read -r -a elf_header <<< "$(od -An -N20 -v -t x1 "$staged" | tr '\n' ' ')"
  if [[ "${elf_header[*]:0:6}" != "7f 45 4c 46 02 01" ||
        "${elf_header[*]:18:2}" != "$elf_machine 00" ]]; then
    printf 'Expected %s to be a %s ELF executable.\n' "$name" "$image_platform" >&2
    exit 2
  fi
  printf '%s_sha256 %s\n' "$name" "$(digest "$staged")" >> "$evidence_dir/provenance.txt"
}
stage_executable tokn-session
stage_executable sdk_opencode
grok_test=
codex_test=
zcode_test=
if [[ -n "$grok_bin" ]]; then
  grok_test=sdk_grok_mcp
  stage_executable "$grok_test"
fi
if [[ -n "$codex_package" ]]; then
  codex_test=sdk_codex
  stage_executable "$codex_test"
fi
if [[ -n "$zcode_package" ]]; then
  zcode_test=sdk_zcode
  stage_executable "$zcode_test"
fi

install -m 755 "$TOKN_SDK_OPENCODE_BIN" "$source_dir/opencode"
printf 'opencode_sha256 %s\n' "$(digest "$source_dir/opencode")" >> "$evidence_dir/provenance.txt"
fixture_mounts=(--volume "$source_dir/opencode:/fixtures/opencode:ro")
if [[ -n "$grok_bin" ]]; then
  install -m 755 "$grok_bin" "$source_dir/grok"
  install -m 755 "$bun_bin" "$source_dir/bun"
  printf 'grok_sha256 %s\nbun_sha256 %s\n' "$(digest "$source_dir/grok")" \
    "$(digest "$source_dir/bun")" >> "$evidence_dir/provenance.txt"
  fixture_mounts+=(--volume "$source_dir/grok:/fixtures/grok:ro" --volume "$source_dir/bun:/fixtures/bun:ro")
fi
if [[ -n "$codex_package" ]]; then
  case "$image_platform" in
    linux/arm64) expected_codex_sha256=3f49a7fa1f4156c98d61080bcd9be48dc83b6071d9af6672432ef70e653149a3 ;;
    linux/amd64) expected_codex_sha256=82cd812737404747562f9231a17d55e55a75647715dfe936b95fc067653f80c1 ;;
  esac
  install -m 644 "$codex_package" "$source_dir/codex-package.tar.gz"
  codex_sha256=$(digest "$source_dir/codex-package.tar.gz")
  if [[ "$codex_sha256" != "$expected_codex_sha256" ]]; then
    printf 'Codex package SHA-256 does not match the pinned 0.163.0-alpha.11 package for %s.\n' "$image_platform" >&2
    exit 2
  fi
  printf 'codex_package_sha256 %s\n' "$codex_sha256" >> "$evidence_dir/provenance.txt"
  fixture_mounts+=(--volume "$source_dir/codex-package.tar.gz:/fixtures/codex-package.tar.gz:ro")
fi
if [[ -n "$zcode_package" ]]; then
  if [[ "$image_platform" != linux/arm64 ]]; then
    printf 'The ZCode fixture requires Linux ARM64, got %s.\n' "$image_platform" >&2
    exit 2
  fi
  install -m 644 "$zcode_package" "$source_dir/zcode-package.tar.gz"
  printf 'zcode_package_sha256 %s\n' "$(digest "$source_dir/zcode-package.tar.gz")" >> "$evidence_dir/provenance.txt"
  fixture_mounts+=(--volume "$source_dir/zcode-package.tar.gz:/fixtures/zcode-package.tar.gz:ro")
fi

"$engine" run --rm --pull never --cap-drop ALL --security-opt=no-new-privileges \
  --init --network none "${fixture_mounts[@]}" \
  --volume "$source_dir/artifacts:/artifacts:ro" --workdir /tmp \
  "$image_id" sh -eu -c '
    unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
    # Keep native executable paging off the host bind mount during the
    # adapters’ startup deadlines, especially on Docker Desktop and Podman VM.
    binaries=$(mktemp -d)
    printf "Executable SHA-256\n"
    for artifact in tokn-session "$@"; do
      if [ -n "$artifact" ]; then
        install -m 755 "/artifacts/$artifact" "$binaries/$artifact"
        sha256sum "$binaries/$artifact"
      fi
    done
    export TOKN_SDK_TEST_CLI="$binaries/tokn-session"
    suite="$binaries/$1"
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
      if [ "${2:-}" = codex ]; then export CODEX_HOME="$fixture/codex"; fi
      if [ "${2:-}" = zcode ]; then
        export ZCODE_DATA_BASE_DIR="$HOME" ZCODE_SESSION_DB_PATH="$fixture/sessions.sqlite"
        export ZCODE_STORAGE_DIR="$fixture/storage" ZCODE_LOG_DIR="$fixture/logs"
      fi
      mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" || exit
      trap "\$TOKN_SDK_TEST_CLI daemon stop" EXIT
      if ! "$suite" --ignored --list | grep -Fx "$1: test" >/dev/null; then
        printf "Missing SDK acceptance case %s\n" "$1" >&2
        exit 1
      fi
      "$suite" --ignored --exact "$1" --nocapture
    )
    run_codex_requirement_case() (
      requirements=/etc/codex/requirements.toml
      if [ -e "$requirements" ] || [ -L "$requirements" ]; then
        printf "The isolated Codex enterprise fixture requires an unused system requirements path.\n" >&2
        exit 1
      fi
      mkdir -p /etc/codex || exit
      (set -C; umask 077; printf "[features]\nview_image = true\n" > "$requirements") || exit
      trap "rm -f -- /etc/codex/requirements.toml" EXIT
      export TOKN_SDK_TEST_CODEX_REQUIREMENTS="$requirements"
      run_case "$1" codex
    )
    result=0
    run_case sdk_recovers_questions_permissions_and_turns_in_the_original_session || result=1
    run_case child_attention::sdk_answers_child_questions_and_permissions_from_the_exact_parent || result=1
    run_case live_subagents::sdk_interrupts_only_the_selected_opencode_child || result=1
    run_case extensions::sdk_applies_opencode_extensions_to_a_managed_runtime || result=1
    run_case extensions::session_denials::sdk_keeps_opencode_tool_denials_on_one_session || result=1
    run_case planned_ownership::sdk_releases_opencode_planned_ownership_after_model_refusal || result=1
    run_case planned_ownership::sdk_releases_opencode_planned_ownership_after_tool_denials_refusal || result=1
    if [ -n "$2" ]; then
      suite="$binaries/$2"
      install -m 755 /fixtures/grok "$binaries/grok"
      install -m 755 /fixtures/bun "$binaries/bun"
      version=$("$binaries/grok" --version)
      case "$version" in
        "grok 1.0.96"|"grok 1.0.96 ("*")") printf "Testing %s\n" "$version" ;;
        *) printf "Expected Grok Build 1.0.96, got %s\n" "$version" >&2; exit 1 ;;
      esac
      version=$("$binaries/bun" --version)
      if [ "$version" != 1.3.13 ]; then
        printf "Expected Bun 1.3.13, got %s\n" "$version" >&2
        exit 1
      fi
      export TOKN_SESSION_GROK_EXECUTABLE="$binaries/grok" TOKN_SDK_TEST_BUN="$binaries/bun"
      export GROK_CLAUDE_MCPS_ENABLED=false GROK_CURSOR_MCPS_ENABLED=false GROK_CODEX_MCPS_ENABLED=false
      export GROK_MANAGED_MCPS_ENABLED=false GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED=false GROK_TELEMETRY_ENABLED=false
      run_case sdk_replaces_mcp_tools_in_one_grok_session || result=1
      run_case builtin_subagents::sdk_preserves_grok_builtin_subagent_tools || result=1
      run_case child_attention::sdk_denies_grok_child_approval_through_its_exact_parent || result=1
      run_case questions::sdk_answers_and_cancels_native_grok_root_questions || result=1
      run_case queue::sdk_queues_grok_input_during_a_native_turn || result=1
      run_case session_subagents::sdk_preserves_grok_session_subagent_isolation || result=1
      run_case web_policy::sdk_controls_native_grok_web_tools || result=1
      run_case managed_builtin_subagents::sdk_manages_grok_builtin_subagent_lifecycle || result=1
    fi
    if [ -n "$3" ]; then
      suite="$binaries/$3"
      codex_dir="$binaries/codex-package"
      mkdir "$codex_dir"
      tar --no-same-owner --no-same-permissions -xzf /fixtures/codex-package.tar.gz -C "$codex_dir"
      export TOKN_SESSION_CODEX_EXECUTABLE="$codex_dir/bin/codex"
      version=$("$TOKN_SESSION_CODEX_EXECUTABLE" --version)
      if [ "$version" != "codex-cli 0.163.0-alpha.11" ]; then
        printf "Expected Codex CLI 0.163.0-alpha.11, got %s\n" "$version" >&2
        exit 1
      fi
      printf "Testing %s\n" "$version"
      run_case sdk_reads_codex_named_mcp_status_on_the_observed_instance codex || result=1
      run_case web_policy::sdk_controls_native_codex_web_search codex || result=1
      run_case view_image_policy::sdk_controls_native_codex_view_image codex || result=1
      run_codex_requirement_case view_image_policy::sdk_refuses_codex_view_image_disable_required_by_enterprise || result=1
      run_case mcp_overlay::sdk_manages_codex_profile_mcp_servers codex || result=1
      run_case subagents::sdk_manages_codex_profile_subagent_roles codex || result=1
      run_case live_subagents::sdk_reads_active_codex_children_for_the_exact_parent codex || result=1
      run_case child_attention::sdk_addresses_codex_child_approval codex || result=1
      run_case restart_receipts::sdk_recovers_codex_followup_receipts_after_daemon_restart codex || result=1
      run_case delayed_history::sdk_receives_delayed_codex_history_after_daemon_restart codex || result=1
      run_case managed_history::sdk_follows_native_codex_history_across_ownership_changes codex || result=1
      run_case app_dynamic_tools::sdk_completes_codex_app_tool_calls_on_the_exact_session codex || result=1
      run_case live_binding_recovery::recovers_live_codex_app_tool_binding_after_an_ordered_gap codex || result=1
      run_case live_binding_recovery::recovers_one_live_codex_binding_after_coordinator_overflow codex || result=1
    fi
    if [ -n "$4" ]; then
      suite="$binaries/$4"
      zcode_dir="$binaries/zcode-package"
      mkdir "$zcode_dir"
      tar --no-same-owner --no-same-permissions -xzf /fixtures/zcode-package.tar.gz -C "$zcode_dir"
      export TOKN_SDK_TEST_ZCODE_NODE="$zcode_dir/bin/node" TOKN_SDK_TEST_ZCODE_ENTRY="$zcode_dir/agent/zcode.cjs"
      version=$("$TOKN_SDK_TEST_ZCODE_NODE" --version)
      if [ "$version" != v24.14.0 ]; then
        printf "Expected Node.js 24.14.0, got %s\n" "$version" >&2
        exit 1
      fi
      version=$("$TOKN_SDK_TEST_ZCODE_NODE" "$TOKN_SDK_TEST_ZCODE_ENTRY" --version)
      if [ "$version" != 0.18.0 ]; then
        printf "Expected ZCode CLI 0.18.0, got %s\n" "$version" >&2
        exit 1
      fi
      printf "Testing ZCode CLI %s\n" "$version"
      run_case sdk_hides_zcode_tools_for_one_queued_input zcode || result=1
      run_case initial_hidden_tools::sdk_hides_zcode_tools_for_the_exact_first_prompt zcode || result=1
      run_case live_subagents::sdk_stops_only_the_observed_zcode_child_execution zcode || result=1
      run_case subagent_profiles::sdk_configures_zcode_subagent_profiles_across_recovery zcode || result=1
      run_case mcp_form::sdk_answers_zcode_mcp_forms_in_the_exact_session zcode || result=1
      run_case version_recovery::sdk_recovers_zcode_capabilities_after_version_probe_timeout zcode || result=1
      run_case mcp_isolation::sdk_restores_zcode_mcp_inheritance_on_cold_attach zcode || result=1
      run_case mcp_isolation::live_apply::sdk_applies_saved_mcp_to_one_idle_zcode_session zcode || result=1
      run_case mcp_isolation::overflow_recovery::recovers_zcode_mcp_generations_after_coordinator_overflow zcode || result=1
    fi
    exit "$result"
  ' sh sdk_opencode "$grok_test" "$codex_test" "$zcode_test" 2>&1 | tee "$evidence_dir/acceptance.log"
printf 'SDK Docker acceptance passed. Evidence: %s\n' "$evidence_dir"
