#!/bin/sh
# The browser that the service starts (BOODMO_CHROME points here). It adds the flags Chrome needs in a container,
# because the service has no setting for extra browser flags. `exec` keeps the process id, so the service's
# process-group kill still stops Chrome and all its children.

# Docker gives /dev/shm only 64 MB, which makes Chrome tabs crash; use /tmp instead.
set -- --disable-dev-shm-usage "$@"

# Chrome's sandbox needs namespaces that Docker's default seccomp profile blocks. Either run the container with
# a Chrome seccomp profile / --cap-add=SYS_ADMIN, or (e.g. on Azure Container Apps) set BOODMO_CHROME_NO_SANDBOX=true.
if [ "${BOODMO_CHROME_NO_SANDBOX:-false}" = "true" ]; then
  set -- --no-sandbox "$@"
fi

exec /usr/bin/google-chrome-stable "$@"
