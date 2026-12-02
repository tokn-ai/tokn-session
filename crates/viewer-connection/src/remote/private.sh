set -eu

case "${HOME:-}" in /*) ;; *) exit 72 ;; esac
viewer="$HOME/.tokn/sessions/viewer"

private_directory() {
  [ -d "$1" ] && [ ! -L "$1" ] && [ -O "$1" ] || return 1
  writable=$(find "$1" -prune \( -perm -0020 -o -perm -0002 \) -print 2>/dev/null) || return 1
  [ -z "$writable" ]
}

private_viewer_directory() {
  private_directory "$HOME" && private_directory "$HOME/.tokn" &&
    private_directory "$HOME/.tokn/sessions" && private_directory "$viewer"
}

private_server() {
  [ ! -L "$1" ] && [ -O "$1" ] &&
    [ "$(find "$1" -prune -type f -perm 0700 -print 2>/dev/null)" = "$1" ]
}
