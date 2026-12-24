#!/usr/bin/env bash
# Regression guard for on-demand staging on the production VM (#605): the two
# stacks share a host and one Caddy, so check they cannot affect each other.
#
# Run: scripts/test_oci_staging.sh   (needs docker compose; starts no containers)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
STAGING_WF="$REPO_ROOT/.github/workflows/deploy-oci-staging.yml"

fail() { echo "❌ $*" >&2; exit 1; }
pass() { echo "✅ $*"; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# ---------------------------------------------------------------------------
# 1. Compose isolation, checked on the resolved configuration
# ---------------------------------------------------------------------------
export DB_PASSWORD=x PUBLIC_IP=192.0.2.1 DOMAIN=app.example.org IMAGE_TAG=abc
# All profiles, or services behind one would go unchecked.
STAGING_DOMAIN=stg.example.org docker compose --env-file /dev/null --profile '*' \
  -f "$REPO_ROOT/docker-compose.oci.yml" config --format json >"$WORK/prod.json"
docker compose --env-file /dev/null --profile '*' \
  -f "$REPO_ROOT/docker-compose.staging.yml" config --format json >"$WORK/staging.json"

python3 - "$WORK/prod.json" "$WORK/staging.json" <<'PY' || fail "stacks are not isolated"
import json, sys
prod, stg = (json.load(open(p)) for p in sys.argv[1:])

def check(ok, msg):
    if not ok:
        raise SystemExit(f"❌ {msg}")

def disjoint(what, a, b):
    check(not set(a) & set(b), f"{what} shared by both stacks: {sorted(set(a) & set(b))}")

P, S = prod["services"], stg["services"]
check(prod["name"] != stg["name"], "same compose project name")
# Compose publishes each service name as a DNS alias on every network it joins,
# so a shared name on the edge network could send production traffic to staging.
disjoint("service names", P, S)
names = lambda svcs: [v["container_name"] for v in svcs.values()]
disjoint("container names", names(P), names(S))
images = lambda svcs: [v["image"] for v in svcs.values() if "build" in v or "ymatch-" in v["image"]]
disjoint("app images", images(P), images(S))
disjoint("volumes", [v["name"] for v in prod["volumes"].values()],
         [v["name"] for v in stg["volumes"].values()])

nets = lambda cfg: {k: v["name"] for k, v in cfg["networks"].items()}
shared = set(nets(prod).values()) & set(nets(stg).values())
check(shared == {"ymatch_edge"}, f"shared networks must be only ymatch_edge, got {shared}")
on_edge = lambda cfg: {s for s, v in cfg["services"].items()
                       if any(nets(cfg)[n] == "ymatch_edge" for n in v.get("networks", {}))}
check(on_edge(prod) == {"caddy"}, f"only caddy may join the edge network, got {on_edge(prod)}")
check(on_edge(stg) == {"staging-backend", "staging-frontend"}, f"staging on edge: {on_edge(stg)}")
check("caddy" in P and {"ymatch", "edge"} <= set(P["caddy"]["networks"]), "caddy must join both networks")

for name, svc in S.items():
    check(not svc.get("ports"), f"{name} must not publish ports")
    check(svc.get("restart") == "no", f"{name} must not start on boot")
    check(svc.get("mem_limit") and svc.get("cpus"), f"{name} needs CPU and memory limits")
    # 2 is the lowest value; containers without one count as 1024 (#615).
    check(svc.get("cpu_shares") == 2, f"{name} must yield the CPU to production")
    check("build" not in svc, f"{name} must not be buildable on the VM")
    check(svc.get("logging", {}).get("options", {}).get("max-size") == "10m", f"{name} needs a log cap")
total_cpus = sum(float(svc["cpus"]) for svc in S.values())
check(total_cpus <= 0.5 + 1e-9, f"staging may use {total_cpus} cores, more than 0.5")
for name, svc in P.items():
    check(not svc.get("cpu_shares"), f"{name} must keep the default CPU weight")
check("@staging-db:" in S["staging-backend"]["environment"]["DATABASE_URL"], "staging must use its own DB")
PY
pass "staging and production share only the edge network"

# ---------------------------------------------------------------------------
# 2. Production wiring for the staging hostname
# ---------------------------------------------------------------------------
site() { python3 -c 'import json,sys; print(json.load(sys.stdin)["services"]["caddy"]["environment"]["STAGING_SITE"])'; }
[ "$(site <"$WORK/prod.json")" = "stg.example.org" ] || fail "STAGING_DOMAIN must reach Caddy"
unset STAGING_DOMAIN
got="$(docker compose --env-file /dev/null -f "$REPO_ROOT/docker-compose.oci.yml" config --format json | site)"
[[ "$got" == http://* ]] || fail "without STAGING_DOMAIN Caddy must not request a certificate, got: $got"
pass "Caddy serves staging only when STAGING_DOMAIN is set"

# shellcheck source=oci_deploy_common.sh
source "$SCRIPT_DIR/oci_deploy_common.sh"
( unset DUCKDNS_SUBDOMAIN DUCKDNS_SUBDOMAINS
  STAGING_DOMAIN=stg.example.org
  oci_require_domain
  [ "$DUCKDNS_SUBDOMAINS" = "app,stg" ] ) || fail "DuckDNS sidecar must refresh both names"
( unset DUCKDNS_SUBDOMAIN DUCKDNS_SUBDOMAINS
  oci_require_domain
  [ "$DUCKDNS_SUBDOMAINS" = "app" ] ) || fail "DuckDNS sidecar must refresh only production"
STAGING_DOMAIN=stg.example.org oci_write_oci_stack_env "$WORK" >/dev/null
( unset STAGING_DOMAIN DOMAIN; oci_load_domain_env "$WORK"
  [ "${STAGING_DOMAIN:-}" = stg.example.org ] ) || fail "manual redeploys must keep STAGING_DOMAIN"
pass "STAGING_DOMAIN survives redeploys and reaches DuckDNS"

# ---------------------------------------------------------------------------
# 3. oci_staging.sh (mocked docker)
# ---------------------------------------------------------------------------
mkdir -p "$WORK/bin" "$WORK/repo/scripts"
cp "$SCRIPT_DIR/oci_staging.sh" "$SCRIPT_DIR/oci_deploy_common.sh" "$WORK/repo/scripts/"
cat >"$WORK/bin/docker" <<'MOCK'
#!/bin/sh
echo "$*" >>"$DOCKER_LOG"
case "$1 $2" in
  "network inspect") exit "${NETWORK_RC:-0}" ;;
  "compose -f") exit "${UP_RC:-0}" ;;
  "inspect -f") case "$3" in *State.Running*) echo "${BACKEND_RUNNING:-true}" ;; esac ;;
  "image ls") printf 'abc\nold\nolder\n' ;;
esac
MOCK
chmod +x "$WORK/bin/docker"
export DOCKER_LOG="$WORK/docker.log" STAGING_SETTLE_SECONDS=0
run() { : >"$DOCKER_LOG"; PATH="$WORK/bin:$PATH" "$WORK/repo/scripts/oci_staging.sh" "$@"; }

run up >/dev/null || fail "up failed"
grep -q 'docker-compose.staging.yml up -d --no-build --wait' "$DOCKER_LOG" || fail "up must start prebuilt images"
grep -qx 'image rm ymatch-staging-backend:older' "$DOCKER_LOG" || fail "old staging images must be pruned"
grep -qE '(image rm|image ls.*) ymatch-(backend|frontend)' "$DOCKER_LOG" && fail "staging must not touch production images"
if UP_RC=1 run up >/dev/null 2>&1; then fail "a failed start must fail the job"; fi
grep -qx 'image rm ymatch-staging-backend:older' "$DOCKER_LOG" || fail "failed starts must still prune images"
if out="$(BACKEND_RUNNING=false run up 2>&1)"; then fail "a backend that exits must fail the job"; fi
[[ "$out" == *"down --volumes"* ]] || fail "a crashed backend must point at the data reset"
grep -q 'logs --tail 30 ymatch_staging_backend' "$DOCKER_LOG" || fail "a crashed backend must show its log"
if NETWORK_RC=1 run up >/dev/null 2>&1; then fail "up must fail without the edge network"; fi
if IMAGE_TAG="" run up >/dev/null 2>&1; then fail "up must require IMAGE_TAG"; fi
( unset DB_PASSWORD IMAGE_TAG; run down >/dev/null ) || fail "down must not need secrets"
grep -qx 'compose -p ymatch-staging down' "$DOCKER_LOG" || fail "down must target only the staging project"
grep -qE -- '-v|--volumes' "$DOCKER_LOG" && fail "down must keep staging data"
pass "oci_staging.sh only touches the staging project"

# ---------------------------------------------------------------------------
# 4. Workflow triggers: this job runs code from the deployed commit with the
#    production host's SSH key on disk.
# ---------------------------------------------------------------------------
grep -qE '^  (workflow_run|pull_request|pull_request_target|push):' "$STAGING_WF" \
  && fail "staging must only run on workflow_dispatch and schedule"
grep -qE '^  workflow_dispatch:' "$STAGING_WF" || fail "staging needs a manual trigger"
pass "staging runs only on demand"

# ---------------------------------------------------------------------------
# 5. Operational tools must be able to tell the two stacks apart
# ---------------------------------------------------------------------------
grep -q "name NOT LIKE 'ymatch_staging%'" "$REPO_ROOT/terraform/newrelic/alerts.tf" \
  || fail "the container-count alert must ignore staging, or it hides a production outage"
grep -qF 'DB_CONTAINER:-ymatch_db' "$SCRIPT_DIR/grant_role.sh" || fail "grant_role.sh must be able to target staging"
pass "alerts and role grants distinguish staging"

echo "All staging checks passed."
