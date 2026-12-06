#!/bin/sh
# Test-only Node prefix that delays its first version invocation.
set -eu

trace=${TOKN_SDK_ZCODE_VERSION_TRACE:?}
pinned_node=${TOKN_SDK_ZCODE_PINNED_NODE:?}

record() {
  read -r uptime _ < /proc/uptime
  printf '%s %s\n' "$1" "$uptime" >> "$trace"
}

require_first_reaped() {
  read -r first_pid < "$trace.first_pid"
  if kill -0 "$first_pid" 2>/dev/null; then
    record first_probe_still_running
    exit 1
  fi
}

case "${2:-}" in
  --version)
    if (set -C; printf '%s\n' "$$" > "$trace.first_pid") 2>/dev/null; then
      record first_probe_started
      # Use a timer inside the same process. An external sleep could outlive
      # the killed launcher and retain its stdout pipe.
      exec "$pinned_node" -e '
        const fs = require("node:fs");
        const { spawnSync } = require("node:child_process");
        const [bundle, trace] = process.argv.slice(1);
        setTimeout(() => {
          fs.appendFileSync(trace, "first_probe_delay_finished\n");
          const version = spawnSync(process.execPath, [bundle, "--version"], { stdio: "inherit" });
          process.exitCode = version.status ?? 1;
        }, 30000);
      ' "$1" "$trace"
    fi
    require_first_reaped
    record retry_probe_started
    ;;
  app-server)
    require_first_reaped
    record app_server_started
    ;;
esac

exec "$pinned_node" "$@"
