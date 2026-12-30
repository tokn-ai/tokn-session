#!/usr/bin/env bash
set -euo pipefail

# Check the full runtime dependency graph, including indirect paths through
# provider libraries. Test fixtures can use the host to exercise real sessions.
for layer in engine source service; do
  package=tokn-session-$layer
  cargo tree --locked --color never --edges normal --prefix none -p "$package" |
    awk -v package="$package" -v layer="$layer" '
      function forbidden(dep) {
        if (layer == "engine") return dep != "tokn-session-core"
        if (dep ~ /-adapter$|^tokn-(viewer-|session-(viewer|client|daemon|sdk|cli)$)/) return 1
        return layer == "source" && dep ~ /^tokn-(interaction-|session-(engine|service)$)/
      }
      $1 != package && $1 ~ /^tokn-/ && !seen[$1]++ && forbidden($1) {
        print package " depends on " $1 ". Check docs/session-architecture.md" > "/dev/stderr"
        failed = 1
      }
      END { exit failed }
    '
done
