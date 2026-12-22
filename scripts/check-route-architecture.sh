#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Search every file the builder reads under the given paths: hidden, ignored
# and symlinked ones included. A match is any output, because find's status
# also counts the files that did not match.
search() {
  local flag="$1" pattern="$2" found
  shift 2
  found=$(find -L "$@" -type f -exec grep "$flag" -E -- "$pattern" {} +) || true
  [[ -n "$found" ]] && printf '%s\n' "$found"
}

if search -Hn \
  'session_view|session_route|pub fn [a-zA-Z0-9_]+_route[[:space:]]*\(' \
  "$ROOT/route/src" "$ROOT/route/files"; then
  echo "route-facing dispatch facade found; route composition belongs in route/files" >&2
  exit 1
fi

if search -Hn \
  'crate::(workflow::)?[a-zA-Z0-9_]+_route[[:space:]]*\(' \
  "$ROOT/route/files"; then
  echo "route file delegates to a route-mirroring facade" >&2
  exit 1
fi

# Route files must not touch the secret namespace. The `creds` key and every
# key under `creds/` are in it too, whichever store call reads them.
if search -l \
  'store_get_secret|secret_key|load_secret_bytes|load_secret_json|"secrets"|"creds[/"]' \
  "$ROOT/route/files"; then
  echo "route files must not reference secret-namespace accessors or creds keys" >&2
  exit 1
fi

route_count="$(
  find "$ROOT/route/files" -type f -name '*.rs' | wc -l | tr -d ' '
)"
if [[ "$route_count" != "25" ]]; then
  echo "expected 25 file-based route controllers, found $route_count" >&2
  exit 1
fi

echo "checked 25 file-based route controllers"
