registration="$viewer/viewer-host.json"
if private_viewer_directory && [ ! -L "$registration" ] && [ -O "$registration" ] &&
    [ "$(find "$registration" -prune -type f -links 1 -perm 0600 -print 2>/dev/null)" = "$registration" ]; then
  # The owner may withdraw the registration during shutdown.
  cat "$registration" 2>/dev/null || [ ! -e "$registration" ]
fi
