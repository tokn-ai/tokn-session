set -eu

registration="${HOME:?}/.tokn/sessions/viewer/viewer-host.json"
if [ -f "$registration" ] && [ ! -L "$registration" ]; then
  # The owner may withdraw the registration during shutdown.
  cat "$registration" 2>/dev/null || [ ! -e "$registration" ]
fi
