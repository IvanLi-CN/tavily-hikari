#!/usr/bin/env bash
set -euo pipefail

# Data plane: `/mcp` and `/api/tavily/*` only. It serves no SPA, admin API or schedulers.
# The core still shares PostgreSQL until the config-snapshot phase.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

PORT="${PORT:-58088}"
BIND_ADDR="${BIND_ADDR:-127.0.0.1}"
# Local dev only: role-specific anchors keep the derived xray runtime
# directory separate from the other process.
DB_PATH="${DB_PATH:-tavily_proxy-core.db}"
XRAY_RUNTIME_DIR="${XRAY_RUNTIME_DIR:-data/xray-runtime-core}"
RUST_LOG="${RUST_LOG:-info}"

pushd "$ROOT_DIR" >/dev/null

CMD=(cargo run --bin tavily-hikari -- --role core --bind "$BIND_ADDR" --port "$PORT" --db-path "$DB_PATH")

echo "Starting data-plane core in foreground on $BIND_ADDR:$PORT..."
exec env RUST_LOG="$RUST_LOG" XRAY_RUNTIME_DIR="$XRAY_RUNTIME_DIR" "${CMD[@]}"
