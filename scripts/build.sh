#!/usr/bin/env bash
# Build every route component into petal/near-intents/. The release workflow
# runs this with PETAL_BIN set to the CLI it built and PETAL_COMPILE_TIME_SECRET
# set to the partner JWT; elsewhere scripts/petal.sh runs the CLI of this
# Petal's SDK release.
set -euo pipefail

if [[ "${PETAL_COMPILE_TIME_SECRET+x}" == "x" ]]; then
  if [[ -z "$PETAL_COMPILE_TIME_SECRET" ]]; then
    echo "PETAL_COMPILE_TIME_SECRET is not configured" >&2
    exit 1
  fi
  export NEAR_INTENTS_PARTNER_JWT="$PETAL_COMPILE_TIME_SECRET"
  unset PETAL_COMPILE_TIME_SECRET
fi

exec "$(dirname -- "$0")/petal.sh" build
