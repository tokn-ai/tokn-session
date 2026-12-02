umask 077

root="$viewer/ssh"
directory="$root/$1"
expected=$2
binary="$directory/tokn-viewer-api"

if command -v sha256sum >/dev/null 2>&1; then
  hash_file() { sha256sum < "$1"; }
elif command -v shasum >/dev/null 2>&1; then
  hash_file() { shasum -a 256 < "$1"; }
else
  exit 71
fi

private_directory "$HOME" || exit 72
for parent in "$HOME/.tokn" "$HOME/.tokn/sessions" "$viewer" "$root" "$directory"; do
  if [ ! -e "$parent" ] && [ ! -L "$parent" ]; then
    mkdir "$parent" 2>/dev/null || [ -d "$parent" ]
  fi
  private_directory "$parent" || exit 72
done
[ ! -d "$binary" ] && [ ! -L "$binary" ] || exit 72
temporary=$(mktemp "$directory/.server.XXXXXXXX")
trap 'rm -f "$temporary"' EXIT
trap 'exit 1' HUP INT TERM
cat > "$temporary"
observed=$(hash_file "$temporary")
[ "${observed%% *}" = "$expected" ] || exit 73
chmod 700 "$temporary"

# Publish only the fully verified file. Concurrent transfers of the same
# immutable release can reuse the winner. Never replace an existing binary.
ln "$temporary" "$binary" 2>/dev/null || :
private_server "$binary" || exit 72
existing=$(hash_file "$binary")
[ "${existing%% *}" = "$expected" ] || exit 72
