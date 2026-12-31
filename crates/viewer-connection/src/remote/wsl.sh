# WSL runs the distribution's default user without a login shell. Keep the
# normal per-user install locations on PATH for the daemon and its adapters.
PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
export PATH

registration="$viewer/viewer-host.json"
owner="$viewer/viewer-host-owner.lock"

# Reuse an active supervisor, even when no separate CLI is installed. A
# registration can outlive its process after an abrupt WSL shutdown.
if [ ! -s "$registration" ] || { [ -f "$owner" ] && command -v flock >/dev/null && flock -n "$owner" true; }; then
  command -v tokn-session >/dev/null || exit 74
  tokn-session daemon start </dev/null >/dev/null || exit 75
fi
