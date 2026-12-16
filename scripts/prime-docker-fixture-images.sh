#!/usr/bin/env bash
# Docker Hub throttles anonymous pulls per runner IP, and the CI fixtures only need the
# image to exist locally. Try the public mirror first, fall back to Docker Hub, and retry
# each source: both paths fail per runner IP for short windows.
set -euo pipefail

if [[ $# -eq 0 ]]; then
  echo "usage: $0 <image-ref> [<image-ref>...]" >&2
  exit 2
fi

try_pull() {
  local source="$1" attempt
  for attempt in 1 2 3; do
    if docker pull --quiet "$source"; then
      return 0
    fi
    echo "pull attempt ${attempt} for ${source} failed" >&2
    sleep 15
  done
  return 1
}

for ref in "$@"; do
  if docker image inspect "$ref" >/dev/null 2>&1; then
    echo "${ref} is already present"
    continue
  fi
  for source in "mirror.gcr.io/${ref}" "${ref}"; do
    if try_pull "$source"; then
      docker tag "$source" "$ref"
      echo "primed ${ref} from ${source}"
      continue 2
    fi
  done
  echo "could not obtain ${ref}" >&2
  exit 1
done
