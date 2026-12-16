#!/usr/bin/env bash
# Docker Hub throttles anonymous pulls per runner IP, and the CI fixtures only need the
# image to exist locally. Take it from the public mirror first, then fall back to Docker Hub.
set -euo pipefail

if [[ $# -eq 0 ]]; then
  echo "usage: $0 <image-ref> [<image-ref>...]" >&2
  exit 2
fi

for ref in "$@"; do
  if docker image inspect "$ref" >/dev/null 2>&1; then
    echo "$ref is already present"
    continue
  fi
  for source in "mirror.gcr.io/$ref" "$ref"; do
    if docker pull --quiet "$source"; then
      docker tag "$source" "$ref"
      echo "primed $ref from $source"
      continue 2
    fi
    echo "could not pull $source" >&2
  done
  echo "could not obtain $ref" >&2
  exit 1
done
