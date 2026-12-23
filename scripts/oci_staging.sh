#!/bin/bash
# Start or stop the on-demand staging stack (#605). Run ON the OCI VM, from a
# checkout separate from production's (CI uses ~/ymatch-staging).
#
# Usage:
#   IMAGE_TAG=... DB_PASSWORD=... ./scripts/oci_staging.sh up
#   ./scripts/oci_staging.sh down      # keeps the staging database and uploads
#
# `up` runs images CI already loaded (ymatch-staging-*:IMAGE_TAG); it never builds.
# Optional env for `up`: VAPID_PUBLIC_KEY / VAPID_PRIVATE_KEY / VAPID_SUBJECT

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
# shellcheck source=oci_deploy_common.sh
source "$SCRIPT_DIR/oci_deploy_common.sh"

# Not production's image names: the frontend bakes in its public URL, so the
# same commit gives a different image per environment.
OCI_APP_IMAGES=(ymatch-staging-backend ymatch-staging-frontend)

staging_up() {
  : "${IMAGE_TAG:?Set IMAGE_TAG to the tag of the images CI loaded}"
  : "${DB_PASSWORD:?Set DB_PASSWORD}"
  export IMAGE_TAG DB_PASSWORD

  if ! docker network inspect ymatch_edge >/dev/null 2>&1; then
    echo "ERROR: network ymatch_edge not found. Deploy production first; its Caddy serves staging." >&2
    return 1
  fi
  oci_require_prebuilt_images

  local previous_images
  previous_images="$(oci_running_app_images)"
  local rc=0
  docker compose -f "$REPO_DIR/docker-compose.staging.yml" up -d --no-build --wait || rc=$?
  # Also after a failure, or repeated attempts would fill production's disk.
  oci_prune_app_images "$previous_images"

  # The backend migrates its database on startup and exits if that fails.
  sleep "${STAGING_SETTLE_SECONDS:-5}"
  if [ "$(docker inspect -f '{{.State.Running}}' ymatch_staging_backend 2>/dev/null)" != "true" ]; then
    docker logs --tail 30 ymatch_staging_backend >&2 || true
    echo "ERROR: the staging backend is not running." >&2
    echo "If a migration is missing or changed, the kept database comes from another ref." >&2
    echo "Reset staging data with: docker compose -p ymatch-staging down --volumes" >&2
    return 1
  fi
  return "$rc"
}

case "${1:-}" in
  up) staging_up ;;
  # By project name, so it needs neither the compose file nor its secrets.
  down) cd / && docker compose -p ymatch-staging down ;;
  *)
    echo "Usage: $0 up|down" >&2
    exit 2
    ;;
esac
