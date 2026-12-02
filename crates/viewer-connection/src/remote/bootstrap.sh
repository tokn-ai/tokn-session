set -eu

servers="${HOME:?}/.tokn/sessions/viewer/ssh"
version=$1
protocol=$2

bootstrap_if_compatible() {
  if [ -f "$1" ] && [ -x "$1" ] && reported=$("$1" ssh-info 2>/dev/null) && [ "$reported" = "$protocol" ]; then
    exec "$1" ssh-bootstrap
  fi
}

bootstrap_if_compatible "$servers/$version/tokn-viewer-api"
if external=$(command -v tokn-viewer-api); then
  # A shell alias or function is not a remote executable.
  case "$external" in
    /*) bootstrap_if_compatible "$external" ;;
  esac
fi
for cached in "$servers"/v*/tokn-viewer-api; do
  [ "$cached" != "$servers/$version/tokn-viewer-api" ] || continue
  bootstrap_if_compatible "$cached"
done

os=$(uname -s)
arch=$(uname -m)
printf 'install\n%s %s\n' "$os" "$arch"
if [ "$os" = Linux ]; then
  getconf GNU_LIBC_VERSION 2>/dev/null || printf 'libc unknown\n'
elif [ "$os" = Darwin ]; then
  sw_vers -productVersion 2>/dev/null || printf 'unknown\n'
fi
