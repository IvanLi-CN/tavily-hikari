#!/usr/bin/env bash
set -euo pipefail

# Control plane: Web API, SPA, auth, schedulers and PostgreSQL ownership.
# The core data plane still shares PostgreSQL until the config-snapshot phase.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

PORT="${PORT:-58087}"
BIND_ADDR="${BIND_ADDR:-127.0.0.1}"
# Local dev only: role-specific anchors keep the derived xray runtime
# directory separate from the other process.
DB_PATH="${DB_PATH:-tavily_proxy-control.db}"
XRAY_RUNTIME_DIR="${XRAY_RUNTIME_DIR:-data/xray-runtime-control}"
STATIC_DIR="${STATIC_DIR:-web/dist}"
RUST_LOG="${RUST_LOG:-info}"

pushd "$ROOT_DIR" >/dev/null

CMD=(cargo run --bin tavily-hikari -- --role control --bind "$BIND_ADDR" --port "$PORT" --db-path "$DB_PATH")
if [[ -d "$STATIC_DIR" ]]; then
  CMD+=(--static-dir "$STATIC_DIR")
fi
if [[ "${DEV_OPEN_ADMIN:-}" == "true" || "${DEV_OPEN_ADMIN:-}" == "1" ]]; then
  CMD+=(--dev-open-admin)
fi

echo "Starting control plane in foreground on $BIND_ADDR:$PORT..."
exec env RUST_LOG="$RUST_LOG" XRAY_RUNTIME_DIR="$XRAY_RUNTIME_DIR" "${CMD[@]}"
