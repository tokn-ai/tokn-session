# Control a single request to the fixture's local daemon without changing production code.

start_fixture_reply_relay() {
  local client=$1 gate=$2
  shift 2
  docker exec "$client" sh -eu -c 'umask 077; mkdir "$1"' sh "$gate"
  docker exec -d "$client" /fixture/out/bun /fixture/out/daemon-reply-relay.ts "$gate" "$@"
  wait_for 'the private fixture daemon relay is ready' 40 0.25 docker exec "$client" test -f "$gate/ready"
}

stop_fixture_reply_relay() {
  local client=$1 gate=$2
  docker exec "$client" touch "$gate/stop"
  wait_for 'the original daemon registration is restored' 40 0.25 docker exec "$client" test -f "$gate/restored"
  docker exec "$client" rm -r -- "$gate"
}

fixture_reply_audit() {
  local client=$1 remote=$2 output=$3 id=$4 status=$5 forwarded=$6
  docker exec "$client" cat "$remote" >"$output" 2>/dev/null &&
    jq -e --arg id "$id" --arg status "$status" --argjson forwarded "$forwarded" '
      .request_id == $id and .status == $status and .requests == 1 and .forwarded == $forwarded
    ' "$output" >/dev/null
}

fixture_reply_process() {
  local client=$1 pidfile=$2 operation=$3 expected=$4
  shift 4
  fixture_reply_process_for "$client" "$pidfile" "$operation" "$expected" /fixture/out/tokn-coordinator "$@"
}

fixture_reply_process_for() {
  local client=$1 pidfile=$2 operation=$3 expected=$4 executable=$5
  shift 5
  docker exec "$client" sh -eu -c '
    pidfile=$1 operation=$2 expected=$3 executable=$4
    shift 4
    read -r pid <"$pidfile"
    case "$pid" in ""|*[!0-9]*|0|1) exit 1 ;; esac
    test "$(readlink "/proc/$pid/exe")" = "$executable"
    test "$(tr "\000" "\n" <"/proc/$pid/cmdline" | tail -n "$#")" = "$(printf "%s\n" "$@")"
    start_ticks=$(sed "s/^.*) //" "/proc/$pid/stat" | cut -d " " -f 20)
    case "$start_ticks" in ""|*[!0-9]*) exit 1 ;; esac
    identity="$pid:$start_ticks"
    test -z "$expected" || test "$identity" = "$expected"
    if [ "$operation" = kill ]; then kill -KILL "$pid"; fi
    printf "%s\n" "$identity"
  ' sh "$pidfile" "$operation" "$expected" "$executable" "$@"
}
