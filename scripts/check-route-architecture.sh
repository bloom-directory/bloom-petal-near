#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if rg -n \
  'session_view|session_route|pub fn [a-zA-Z0-9_]+_route[[:space:]]*\(' \
  "$ROOT/route/src" "$ROOT/route/files"; then
  echo "route-facing dispatch facade found; route composition belongs in route/files" >&2
  exit 1
fi

if rg -n \
  'crate::(workflow::)?[a-zA-Z0-9_]+_route[[:space:]]*\(' \
  "$ROOT/route/files"; then
  echo "route file delegates to a route-mirroring facade" >&2
  exit 1
fi

# Route files must not touch the secret namespace. The `creds` key and every
# key under `creds/` are in it too, whichever store call reads them. Search
# every file the builder reads, symlinked ones included.
secret_refs="$(
  find -L "$ROOT/route/files" -type f -exec grep -l -E -- \
    'store_get_secret|secret_key|load_secret_bytes|load_secret_json|"secrets"|"creds[/"]' {} + || true
)"
if [[ -n "$secret_refs" ]]; then
  printf '%s\n' "$secret_refs"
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
