#!/usr/bin/env bash
# Run on a disposable Linux CI runner. Use the private socket, as in core-rest.
set -euo pipefail

uid=$(id -u)
sudo systemctl start "user@${uid}.service"
export XDG_RUNTIME_DIR="/run/user/${uid}"
export DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null
export AOE_REQUIRE_SCOPED_TESTS=1

# A manager in `degraded` state can still start and stop scopes.
if ! state=$(timeout 30s systemctl --user is-system-running --wait) && [[ $state != degraded ]]; then
  echo "systemd user manager not ready: ${state:-unknown state}" >&2
  exit 1
fi
exec "$@"
