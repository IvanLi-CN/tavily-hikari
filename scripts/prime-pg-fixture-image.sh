#!/usr/bin/env bash
# Docker Hub throttles anonymous pulls per runner IP, and the CI fixtures only need the
# image to exist locally. Take it from the public mirror first, then fall back to Docker Hub.
set -euo pipefail

if docker image inspect postgres:18 >/dev/null 2>&1; then
  echo "postgres:18 is already present"
  exit 0
fi

for source in mirror.gcr.io/library/postgres:18 postgres:18; do
  if docker pull --quiet "$source"; then
    docker tag "$source" postgres:18
    echo "primed postgres:18 from $source"
    exit 0
  fi
  echo "could not pull $source" >&2
done

echo "could not obtain the postgres:18 fixture image" >&2
exit 1
