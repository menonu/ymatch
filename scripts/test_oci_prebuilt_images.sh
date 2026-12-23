#!/usr/bin/env bash
# Regression guard for prebuilt images (#603): CI builds the app images on
# GitHub Actions and ships them to the VM; the VM must never compile when
# IMAGE_TAG is set.
#
# Run: scripts/test_oci_prebuilt_images.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

fail() { echo "❌ $*" >&2; exit 1; }
pass() { echo "✅ $*"; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
DOCKER_LOG="$WORK/docker.log"

# shellcheck source=oci_deploy_common.sh
source "$SCRIPT_DIR/oci_deploy_common.sh"

PRESENT_IMAGES=""
IMAGE_LS=""
docker() {
  printf '%s\n' "$*" >>"$DOCKER_LOG"
  case "$1 $2" in
    "image inspect") [[ " $PRESENT_IMAGES " == *" $3 "* ]] ;;
    "image ls") printf '%s\n' "$IMAGE_LS" ;;
    *) return 0 ;;
  esac
}
unset DUCKDNS_TOKEN DUCKDNS_SUBDOMAIN

# 1. Mode switch
IMAGE_TAG="" oci_use_prebuilt_images && fail "empty IMAGE_TAG must mean on-host build"
IMAGE_TAG=new oci_use_prebuilt_images || fail "IMAGE_TAG must enable prebuilt mode"
pass "IMAGE_TAG selects prebuilt mode"

# 2. Missing image is an error naming the image
PRESENT_IMAGES="ymatch-backend:new"
if out="$(IMAGE_TAG=new oci_require_prebuilt_images 2>&1)"; then
  fail "a missing frontend image must fail the deploy"
fi
[[ "$out" == *"ymatch-frontend:new"* ]] || fail "error must name the missing image, got: $out"
PRESENT_IMAGES="ymatch-backend:new ymatch-frontend:new"
IMAGE_TAG=new oci_require_prebuilt_images || fail "present images must pass"
pass "missing prebuilt image fails with its name"

# 3. up never builds in prebuilt mode
: >"$DOCKER_LOG"
IMAGE_TAG=new oci_compose_up_stack "$WORK"
grep -q -- 'up -d --no-build db backend frontend caddy' "$DOCKER_LOG" \
  || fail "prebuilt up must pass --no-build, got: $(cat "$DOCKER_LOG")"
: >"$DOCKER_LOG"
IMAGE_TAG="" oci_compose_up_stack "$WORK"
grep -q -- '--no-build' "$DOCKER_LOG" && fail "on-host mode must not pass --no-build"
pass "compose up uses --no-build only in prebuilt mode"

# 4. Prune keeps the current tag and the newest other one
: >"$DOCKER_LOG"
IMAGE_LS=$'newer\ncurrent\nold\nolder'
IMAGE_TAG=current oci_prune_app_images
removed="$(grep '^image rm' "$DOCKER_LOG" || true)"
for repo in ymatch-backend ymatch-frontend; do
  for tag in old older; do
    grep -qx "image rm $repo:$tag" <<<"$removed" || fail "$repo:$tag must be pruned"
  done
  for tag in current newer; do
    grep -qx "image rm $repo:$tag" <<<"$removed" && fail "$repo:$tag must be kept"
  done
done
pass "image prune keeps current + one rollback version"

# 5. IMAGE_TAG reaches compose through .env
DB_PASSWORD=x PUBLIC_IP=192.0.2.1 DOMAIN=a.example.org IMAGE_TAG=new \
  oci_write_oci_stack_env "$WORK" >/dev/null
grep -qx 'IMAGE_TAG=new' "$WORK/.env" || fail "IMAGE_TAG missing from .env"
for svc in backend frontend; do
  grep -qF "image: ymatch-$svc:\${IMAGE_TAG:-local}" "$REPO_ROOT/docker-compose.oci.yml" \
    || fail "compose service $svc must use ymatch-$svc:\${IMAGE_TAG:-local}"
done
pass "IMAGE_TAG is wired into .env and compose"

# 6. The environment deploy scripts honour prebuilt mode
for f in oci_deploy_production.sh oci_deploy_staging.sh; do
  for fn in oci_use_prebuilt_images oci_require_prebuilt_images oci_prune_app_images; do
    grep -q "$fn" "$SCRIPT_DIR/$f" || fail "$f must call $fn"
  done
done
pass "deploy scripts honour prebuilt mode"

echo "All prebuilt image checks passed."
