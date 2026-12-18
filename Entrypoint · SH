#!/bin/sh
# Starts a virtual screen for headed Chrome, then replaces itself with the service,
# so that tini sends SIGTERM straight to the service and its graceful shutdown runs.
set -eu

if [ "${BOODMO_HEADED:-true}" = "true" ] && [ -z "${DISPLAY:-}" ]; then
  export DISPLAY=:99
  rm -f /tmp/.X99-lock
  Xvfb :99 -screen 0 1920x1080x24 -nolisten tcp -ac >/dev/null 2>&1 &

  i=0
  while [ ! -S /tmp/.X11-unix/X99 ]; do
    i=$((i + 1))
    if [ "$i" -gt 100 ]; then
      echo "Xvfb did not start within 10 seconds" >&2
      exit 1
    fi
    sleep 0.1
  done
fi

exec "$@"
