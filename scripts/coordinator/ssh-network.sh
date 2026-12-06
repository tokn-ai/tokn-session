# Source from the disposable Coordinator Docker test. The runner owns the containers,
# network, and cleanup. SSH credentials are generated inside the fixture only.

start_swarm_ssh_network() {
  network=$(docker network create --driver bridge --internal "swarm-full-ssh-$RANDOM-$RANDOM") || return
  swarm_ssh_alias=swarm-host
}

swarm_ssh_forward_ports() {
  case $1 in
    project) printf '%s\n' '7668' ;;
    fixture) printf '%s\n' '7670 7671' ;;
    dispatch) [[ ${dispatch_recovery:-0} == 1 ]] && printf '%s\n' '7669' ;;
    feedback) [[ ${workspace_review:-0} == 1 ]] && printf '%s\n' '7669' ;;
    *) printf 'Unsupported fixture SSH scope: %s\n' "$1" >&2; return 1 ;;
  esac
}

swarm_ssh_ports_in_state() {
  local client=$1
  shift
  docker exec "$client" sh -eu -c '
    wanted=$1
    shift
    for port do
      address=$(printf "%s:%04X" 0100007F "$port")
      if grep -Eq "^[[:space:]]*[0-9]+:[[:space:]]+$address[[:space:]]+[^[:space:]]+[[:space:]]+0A[[:space:]]" /proc/net/tcp; then
        test "$wanted" = listening
      else
        test "$wanted" = closed
      fi
    done
  ' sh "$@"
}

swarm_ssh_tunnel_ready() {
  local client=$1 scope=$2
  shift 2
  docker exec "$client" sh -eu -c '
    pid=$(cat "/tmp/swarm-ssh/$1.pid")
    test "$(readlink "/proc/$pid/exe")" = /usr/bin/ssh
  ' sh "$scope" >/dev/null 2>&1 && swarm_ssh_ports_in_state "$client" listening "$@"
}

start_swarm_ssh_tunnel() {
  local client=$1 scope=${2:-project} line port
  local -a ports=() forwards=()
  line=$(swarm_ssh_forward_ports "$scope") || return
  read -r -a ports <<< "$line"
  for port in "${ports[@]}"; do
    forwards+=(-L "127.0.0.1:$port:127.0.0.1:$port")
  done
  if ! docker exec "$client" test ! -e "/tmp/swarm-ssh/$scope.pid"; then
    printf 'Stop the existing fixture %s forward before starting it again.\n' "$scope" >&2
    return 1
  fi
  docker exec -d "$client" sh -eu -c '
    scope=$1
    host=$2
    shift 2
    echo "$$" >"/tmp/swarm-ssh/$scope.pid"
    exec /usr/bin/ssh -4 -NT -F /dev/null -p 2222 \
      -i /tmp/swarm-ssh/client -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
      -o UserKnownHostsFile=/tmp/swarm-ssh/known_hosts -o GlobalKnownHostsFile=/dev/null \
      -o StrictHostKeyChecking=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=4 \
      "$@" "fixture-tunnel@$host" >"/tmp/swarm-ssh/$scope.log" 2>&1
  ' sh "$scope" "$swarm_ssh_alias" "${forwards[@]}" || return
  if ! wait_for "The fixture $scope SSH forward" 40 0.25 swarm_ssh_tunnel_ready "$client" "$scope" "${ports[@]}"; then
    docker exec "$client" tail -12 "/tmp/swarm-ssh/$scope.log" >&2 || true
    return 1
  fi
}

stop_swarm_ssh_tunnel() {
  local client=$1 scope=${2:-project} line
  local -a ports=()
  line=$(swarm_ssh_forward_ports "$scope") || return
  read -r -a ports <<< "$line"
  docker exec "$client" sh -eu -c '
    file="/tmp/swarm-ssh/$1.pid"
    [ -f "$file" ] || exit 0
    pid=$(cat "$file")
    case "$pid" in ""|*[!0-9]*|0|1) exit 1 ;; esac
    if kill -0 "$pid" 2>/dev/null && ! grep -qs "^State:.*Z" "/proc/$pid/status"; then
      test "$(readlink "/proc/$pid/exe")" = /usr/bin/ssh
      kill -TERM "$pid"
    fi
    rm -f "$file"
  ' sh "$scope" || return
  wait_for "The fixture $scope SSH forward to close" 40 0.25 swarm_ssh_ports_in_state "$client" closed "${ports[@]}"
}

swarm_ssh_server_ready() {
  docker exec "$1" /usr/bin/ssh-keyscan -T 1 -p 2222 "$swarm_ssh_alias" 2>/dev/null |
    grep 'ssh-ed25519' >/dev/null
}

configure_swarm_ssh_network() {
  local container owner_ns reviewer_ns observer_ns bindings published allowed_key_policy
  local key_policy='restrict,port-forwarding,permitopen="127.0.0.1:7668",permitopen="127.0.0.1:7670",permitopen="127.0.0.1:7671"'
  local permit_open='127.0.0.1:7668 127.0.0.1:7670 127.0.0.1:7671'
  if [[ ${dispatch_recovery:-0} == 1 || ${workspace_review:-0} == 1 ]]; then permit_open+=' 127.0.0.1:7669'; fi
  if [[ $(docker network inspect --format '{{.Internal}}' "$network") != true ]]; then
    printf '%s\n' 'The fixture SSH bridge must be internal.' >&2
    return 1
  fi
  owner_ns=$(docker exec "$owner" readlink /proc/self/ns/net) || return
  reviewer_ns=$(docker exec "$reviewer" readlink /proc/self/ns/net) || return
  observer_ns=$(docker exec "$observer" readlink /proc/self/ns/net) || return
  if [[ $owner_ns == "$reviewer_ns" || $owner_ns == "$observer_ns" || $reviewer_ns == "$observer_ns" ]]; then
    printf '%s\n' 'The fixture SSH clients and owner must have distinct network namespaces.' >&2
    return 1
  fi
  for container in "$owner" "$reviewer" "$observer"; do
    bindings=$(docker inspect --format '{{len .HostConfig.PortBindings}}' "$container") || return
    published=$(docker port "$container") || return
    if [[ $bindings != 0 || -n $published ]]; then
      printf '%s\n' 'Fixture SSH containers must have no published ports.' >&2
      return 1
    fi
  done

  docker exec "$owner" sh -eu -c '
    install -d -m 0755 /var/lib/swarm-ssh /run/sshd
    useradd -m -s /usr/sbin/nologin fixture-tunnel
    passwd -d fixture-tunnel >/dev/null
    /usr/bin/ssh-keygen -q -t ed25519 -N "" -f /var/lib/swarm-ssh/host
    install -m 0644 /dev/null /var/lib/swarm-ssh/authorized_keys
  ' || return

  for container in "$reviewer" "$observer"; do
    allowed_key_policy=$key_policy
    if [[ ( ${dispatch_recovery:-0} == 1 || ${workspace_review:-0} == 1 ) && $container == "$reviewer" ]]; then
      allowed_key_policy+=',permitopen="127.0.0.1:7669"'
    fi
    docker exec "$container" sh -eu -c '
      install -d -m 0700 /tmp/swarm-ssh
      /usr/bin/ssh-keygen -q -t ed25519 -N "" -f /tmp/swarm-ssh/client
    ' || return
    docker exec "$container" cat /tmp/swarm-ssh/client.pub |
      docker exec -i "$owner" sh -eu -c '
        { printf "%s " "$1"; cat; } >>/var/lib/swarm-ssh/authorized_keys
      ' sh "$allowed_key_policy" || return
    docker exec "$owner" cat /var/lib/swarm-ssh/host.pub |
      docker exec -i "$container" sh -eu -c '
        umask 077
        { printf "[%s]:2222 " "$1"; cat; } > /tmp/swarm-ssh/known_hosts
      ' sh "$swarm_ssh_alias" || return
  done

  docker exec -i "$owner" sh -eu -c '
    cat >/var/lib/swarm-ssh/sshd_config
    /usr/sbin/sshd -t -f /var/lib/swarm-ssh/sshd_config
  ' <<SSHD || return
Port 2222
AddressFamily inet
HostKey /var/lib/swarm-ssh/host
AuthorizedKeysFile /var/lib/swarm-ssh/authorized_keys
AllowUsers fixture-tunnel
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
AuthenticationMethods publickey
UsePAM no
AllowTcpForwarding local
PermitOpen $permit_open
AllowStreamLocalForwarding no
AllowAgentForwarding no
PermitTTY no
PermitUserRC no
X11Forwarding no
MaxSessions 0
SSHD
  docker exec -d "$owner" sh -eu -c '
    exec /usr/sbin/sshd -D -e -f /var/lib/swarm-ssh/sshd_config >/tmp/swarm-sshd.log 2>&1
  ' || return
  if ! wait_for 'The restricted fixture SSH server' 40 0.25 swarm_ssh_server_ready "$reviewer"; then
    docker exec "$owner" tail -12 /tmp/swarm-sshd.log >&2 || true
    return 1
  fi
  for container in "$reviewer" "$observer"; do
    start_swarm_ssh_tunnel "$container" || return
    start_swarm_ssh_tunnel "$container" fixture || return
  done
  jq -n --arg owner "$owner_ns" --arg reviewer "$reviewer_ns" --arg observer "$observer_ns" '{
    transport: "ssh",
    internal_bridge: true,
    network_namespaces: {owner: $owner, reviewer: $reviewer, observer: $observer},
    published_ports: 0,
    forwarding: {project: [7668], fixture: [7670, 7671]}
  }' >"$evidence_dir/ssh-topology.json"
}

record_swarm_ssh_participants() {
  local task=$1 client role direct_status view
  local -a participants=()
  for role in owner reviewer observer; do
    client=${!role}
    view=$(SWARM_FIXTURE_PROJECT_TEXT=0 project "$client" task "$task" |
      jq -ec '{project_id, member_id, task: .task.id, revision}') || return
    participants+=("$view")
  done
  for client in "$reviewer" "$observer"; do
    direct_status=0
    docker exec "$client" curl --noproxy '*' --silent --show-error --connect-timeout 2 --max-time 3 \
      "http://$swarm_ssh_alias:7668/" >/dev/null 2>&1 || direct_status=$?
    if [[ $direct_status != 7 ]]; then
      printf '%s\n' 'A direct connection to the fixture project endpoint was not refused.' >&2
      return 1
    fi
  done
  jq -en --arg task "$task" --argjson owner "${participants[0]}" \
    --argjson reviewer "${participants[1]}" --argjson observer "${participants[2]}" '
    [$owner, $reviewer, $observer] as $views |
    select(
      all($views[]; .task == $task and (.project_id | type == "string") and (.member_id | type == "string")) and
      ([$views[].project_id] | unique | length == 1) and
      ([$views[].member_id] | unique | length == 3)
    ) |
    {project_id: $owner.project_id, task: $task, direct_project_access: false,
      participants: {owner: $owner, reviewer: $reviewer, observer: $observer}}
  ' >"$evidence_dir/ssh-participants.json"
}
