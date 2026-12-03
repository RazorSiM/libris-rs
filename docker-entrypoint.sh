#!/bin/sh
set -e

case "${1:-serve}" in
  serve)
    if [ "${1:-}" = "serve" ]; then
      shift
    fi
    if [ "${LIBRIS_AUTO_MIGRATE:-true}" = "true" ] || [ "${LIBRIS_AUTO_MIGRATE:-}" = "1" ]; then
      /app/api migrate --force
    fi
    exec /app/api serve --host "${APP_HOST:-0.0.0.0}" --port "${APP_PORT:-3000}" "$@"
    ;;
  *)
    exec /app/api "$@"
    ;;
esac
