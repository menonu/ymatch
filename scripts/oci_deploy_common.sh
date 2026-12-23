#!/bin/bash
# Common functions for OCI deploy scripts.
# Source this file from other deploy scripts.
#
# Provides:
#   oci_detect_public_ip [<ip>]           - auto-detect or pass-through
#   oci_load_env_keys <dir> <keys...>     - load listed keys from prior .env if unset
#   oci_load_domain_env <dir>             - load DOMAIN + DUCKDNS_TOKEN only (not DB_PASSWORD)
#   oci_require_domain                    - require DOMAIN; derive/validate DUCKDNS_SUBDOMAIN
#   oci_compose <dir> <args...>           - docker compose with optional ddns profile
#   oci_compose_up_stack <dir>            - up db/backend/frontend/caddy[+duckdns]
#   oci_sync_repo <repo_dir>              - git pull / clone (handles non-git, GH_TOKEN, etc.)
#   oci_get_git_hash <repo_dir>           - rev-parse or "manual"
#   oci_write_compose_env <dir> <vars...> - write .env file for docker compose
#   oci_write_oci_stack_env <dir>         - write standard stack keys
#   oci_prune_build_cache                 - cap BuildKit cache (OCI_BUILD_CACHE_KEEP)
#   oci_use_prebuilt_images               - true when IMAGE_TAG is set (#603)
#   oci_require_prebuilt_images           - fail unless the IMAGE_TAG images are loaded
#   oci_running_app_images                - images of the running app containers
#   oci_prune_app_images [<previous>]     - keep the current + previous app images
#
# Required env (set by caller): DB_PASSWORD, PUBLIC_IP, DOMAIN, GIT_HASH
#   DOMAIN — public FQDN (e.g. from GitHub Actions var OCI_DOMAIN,
#            or the previous compose .env). No hardcoded hostname defaults in scripts.
# Optional env:
#   STAGING_DOMAIN      - FQDN Caddy routes to the on-demand staging stack (#605)
#   DUCKDNS_SUBDOMAIN   - bare DuckDNS name; default: first label of DOMAIN
#   DUCKDNS_TOKEN       - enable the duckdns keep-alive sidecar (A record is
#                         also set by Terraform; deploys never call the DuckDNS
#                         API themselves, #586)
#   IMAGE_TAG           - run images CI already loaded into Docker under this
#                         tag instead of building on this host (#603)
#   GH_TOKEN            - GitHub PAT for HTTPS clone (preferred)
#   GH_SSH_KEY_PATH     - path to SSH key for git clone (alternative)

set -euo pipefail

# Auto-detect public IP from OCI metadata service
oci_detect_public_ip() {
  local ip="${1:-}"
  if [ -n "$ip" ]; then
    echo "$ip"
    return
  fi

  curl -sf -H "Authorization: Bearer Oracle" \
    http://169.254.169.254/opc/v2/vnics/ | \
    python3 -c "import sys,json; print(json.load(sys.stdin)[0]['publicIp'])" 2>/dev/null || \
    curl -sf http://checkip.amazonaws.com || \
    { echo "ERROR: Could not auto-detect public IP. Pass it as argument." >&2; return 1; }
}

# Load selected keys from a prior compose .env if they are currently unset.
# Parses values with Python shlex so round-trips match oci_write_compose_env.
# Does not override already-set (non-empty) environment variables.
oci_load_env_keys() {
  local dir="${1:-$HOME/ymatch}"
  shift
  local env_file="$dir/.env"
  if [ ! -f "$env_file" ] || [ "$#" -eq 0 ]; then
    return 0
  fi

  local key
  for key in "$@"; do
    if [ -n "${!key:-}" ]; then
      continue
    fi
    # shellcheck disable=SC2016
    local value
    value="$(
      KEY="$key" ENV_FILE="$env_file" python3 -c '
import os, shlex
key = os.environ["KEY"]
path = os.environ["ENV_FILE"]
with open(path, encoding="utf-8") as f:
    for raw in f:
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, _, rest = line.partition("=")
        if k != key:
            continue
        # shlex.split undoes shlex.quote (including nested quote forms).
        parts = shlex.split(rest, posix=True)
        print(parts[0] if parts else "")
        break
'
    )" || value=""
    if [ -n "$value" ]; then
      # Assign via nameref-safe printf -v so values can contain spaces/quotes.
      printf -v "$key" '%s' "$value"
      export "$key"
    fi
  done
}

# Load hostname/DNS settings only — never DB_PASSWORD (callers must resolve
# password from positional arg / CI env so CLI password updates are not sticky).
oci_load_domain_env() {
  local dir="${1:-$HOME/ymatch}"
  oci_load_env_keys "$dir" DOMAIN DUCKDNS_TOKEN STAGING_DOMAIN
}

# Backward-compatible alias: domain keys only (not the full compose secret set).
oci_load_compose_env() {
  oci_load_domain_env "$@"
}

# Require DOMAIN (from env, CI var, or prior .env). Always derive
# DUCKDNS_SUBDOMAIN from DOMAIN's first label unless the caller set
# DUCKDNS_SUBDOMAIN *and* it matches DOMAIN (prefix). Mismatched sticky
# subdomains from an old .env are rejected/re-derived.
# Call after oci_load_domain_env. Exports DOMAIN and DUCKDNS_SUBDOMAIN.
oci_require_domain() {
  if [ -z "${DOMAIN:-}" ]; then
    echo "ERROR: DOMAIN is required (set env DOMAIN, GitHub variable OCI_DOMAIN, or a prior .env)." >&2
    return 1
  fi

  local derived="${DOMAIN%%.*}"
  if [ -z "$derived" ] || [ "$derived" = "$DOMAIN" ]; then
    echo "ERROR: DOMAIN='$DOMAIN' must be a multi-label FQDN (or set DUCKDNS_SUBDOMAIN explicitly with a matching prefix)." >&2
    return 1
  fi

  if [ -n "${DUCKDNS_SUBDOMAIN:-}" ]; then
    # Explicit subdomain must be a prefix of DOMAIN (e.g. ymatch + ymatch.duckdns.org).
    case "$DOMAIN" in
      "${DUCKDNS_SUBDOMAIN}".*) ;;
      *)
        echo "WARN: DUCKDNS_SUBDOMAIN='$DUCKDNS_SUBDOMAIN' does not match DOMAIN='$DOMAIN'; re-deriving from DOMAIN." >&2
        DUCKDNS_SUBDOMAIN="$derived"
        ;;
    esac
  else
    DUCKDNS_SUBDOMAIN="$derived"
  fi

  # The sidecar also keeps the staging name on this host (#605).
  DUCKDNS_SUBDOMAINS="$DUCKDNS_SUBDOMAIN"
  if [ -n "${STAGING_DOMAIN:-}" ]; then
    DUCKDNS_SUBDOMAINS+=",${STAGING_DOMAIN%%.*}"
  fi

  export DOMAIN DUCKDNS_SUBDOMAIN DUCKDNS_SUBDOMAINS
}

# True when DuckDNS keep-alive can be enabled for this deploy.
oci_duckdns_enabled() {
  [ -n "${DUCKDNS_TOKEN:-}" ] && [ -n "${DUCKDNS_SUBDOMAIN:-}" ]
}

# Run docker compose against docker-compose.oci.yml with the right --profile.
# Usage: oci_compose <repo_dir> <compose args...>
oci_compose() {
  local dir="${1:?repo dir required}"
  shift
  local profile_args=()
  if oci_duckdns_enabled; then
    profile_args=(--profile ddns)
  fi
  docker compose --env-file "$dir/.env" "${profile_args[@]}" \
    -f "$dir/docker-compose.oci.yml" "$@"
}

# Cap BuildKit cache so on-VM rust/flutter compiles cannot fill the 50GB
# Always Free boot volume (#581). Default keep-storage is 8GB of LRU cache.
# Override with OCI_BUILD_CACHE_KEEP (docker bytes syntax, e.g. 4GB).
# Prune failure is non-fatal so a healthy roll-out is not blocked by GC.
oci_prune_build_cache() {
  local keep="${OCI_BUILD_CACHE_KEEP:-8GB}"
  echo "=== Pruning Docker build cache (keep ${keep}) ==="
  if ! docker builder prune --all --force --keep-storage="$keep"; then
    echo "⚠️  docker builder prune failed; continuing" >&2
  fi
  return 0
}

# App images built by this repo (names match `image:` in docker-compose.oci.yml).
OCI_APP_IMAGES=(ymatch-backend ymatch-frontend)

# Prebuilt mode (#603): CI built the images and loaded them on this host.
oci_use_prebuilt_images() {
  [ -n "${IMAGE_TAG:-}" ]
}

oci_require_prebuilt_images() {
  local repo
  for repo in "${OCI_APP_IMAGES[@]}"; do
    if ! docker image inspect "$repo:$IMAGE_TAG" >/dev/null 2>&1; then
      echo "ERROR: prebuilt image $repo:$IMAGE_TAG is not loaded on this host." >&2
      return 1
    fi
  done
}

# Print the image each running app container uses, one per line. Call before
# `up` so oci_prune_app_images knows which version is the rollback target.
oci_running_app_images() {
  local repo
  for repo in "${OCI_APP_IMAGES[@]}"; do
    # Containers are named after their image, with underscores.
    docker inspect -f '{{.Config.Image}}' "${repo//-/_}" 2>/dev/null || true
  done
}

# Keep the current tag plus one for rollback: the version that was running
# before this deploy (<previous images>, from oci_running_app_images), or the
# newest other tag when that is unknown or unchanged. Non-fatal, like
# oci_prune_build_cache: a finished roll-out must not fail on cleanup.
oci_prune_app_images() {
  local previous_images="${1:-}" current="${IMAGE_TAG:-local}" repo image tag keep
  for repo in "${OCI_APP_IMAGES[@]}"; do
    keep=""
    while read -r image; do
      case "$image" in
        "$repo") keep=latest ;;
        "$repo":*) keep="${image#"$repo":}" ;;
      esac
    done <<<"$previous_images"
    if [ "$keep" = "$current" ]; then
      keep=""
    fi
    # `docker image ls` lists newest first.
    while read -r tag; do
      if [ -z "$tag" ] || [ "$tag" = "$current" ] || [ "$tag" = "<none>" ]; then
        continue
      fi
      keep="${keep:-$tag}"
      if [ "$tag" != "$keep" ]; then
        docker image rm "$repo:$tag" || echo "⚠️  could not remove $repo:$tag; continuing" >&2
      fi
    done < <(docker image ls --format '{{.Tag}}' "$repo")
  done
}

# Start the standard OCI stack; include duckdns when token is present.
oci_compose_up_stack() {
  local dir="${1:?repo dir required}"
  local services=(db backend frontend caddy)
  if oci_duckdns_enabled; then
    services+=(duckdns)
  fi
  local up_args=(-d)
  if oci_use_prebuilt_images; then
    up_args+=(--no-build)
  fi
  oci_compose "$dir" up "${up_args[@]}" "${services[@]}"
}

# Sync the repo to the latest version.
# Handles three cases:
#   1. $repo_dir/.git exists  -> git pull --ff-only
#   2. $repo_dir exists but no .git  -> skip (e.g. deployed via rsync)
#   3. $repo_dir does not exist  -> clone via GH_TOKEN, SSH key, or gh CLI
oci_sync_repo() {
  local repo_dir="${1:-$HOME/ymatch}"

  if [ -d "$repo_dir/.git" ]; then
    echo "Updating existing repo..."
    (cd "$repo_dir" && git pull --ff-only)
  elif [ -d "$repo_dir" ]; then
    echo "Repo exists at $repo_dir but is not a git working tree, skipping update."
  else
    echo "Cloning repo..."
    if [ -n "${GH_TOKEN:-}" ]; then
      git clone "https://x-access-token:${GH_TOKEN}@github.com/menonu/ymatch.git" "$repo_dir"
    elif [ -n "${GH_SSH_KEY_PATH:-}" ]; then
      GIT_SSH_COMMAND="ssh -i ${GH_SSH_KEY_PATH} -o StrictHostKeyChecking=no" \
        git clone git@github.com:menonu/ymatch.git "$repo_dir"
    else
      gh repo clone menonu/ymatch ymatch
    fi
  fi
}

# Get current git short hash; "manual" if not a git repo.
oci_get_git_hash() {
  local repo_dir="${1:-$HOME/ymatch}"
  (cd "$repo_dir" && git rev-parse --short HEAD 2>/dev/null) || echo "manual"
}

# Configure New Relic log forwarding for the ymatch containers.
# Generates /etc/newrelic-infra/logging.d/docker-logs.yml and restarts the agent.
# Containers must already be running.
#
# Args (all optional):
#   $1 = environment label (default: "oci-production")
oci_setup_nr_log_forwarding() {
  local env_label="${1:-oci-production}"
  local logging_dir="/etc/newrelic-infra/logging.d"
  local config_file="$logging_dir/docker-logs.yml"

  # Ensure logging.d exists with permissive permissions
  sudo mkdir -p "$logging_dir"

  # Find running container IDs by service name
  local backend_id caddy_id db_id
  backend_id=$(docker inspect --format='{{.Id}}' ymatch_backend 2>/dev/null || echo "")
  caddy_id=$(docker inspect --format='{{.Id}}' ymatch_caddy 2>/dev/null || echo "")
  db_id=$(docker inspect --format='{{.Id}}' ymatch_db 2>/dev/null || echo "")

  # Build a YAML block with whichever containers are present
  local logs_block=""
  if [ -n "$backend_id" ]; then
    logs_block="${logs_block}  - name: ymatch-backend
    file: /var/lib/docker/containers/${backend_id}/${backend_id}-json.log
    attributes:
      logtype: ymatch-backend
      service: backend
      environment: ${env_label}
"
  fi
  if [ -n "$caddy_id" ]; then
    logs_block="${logs_block}  - name: ymatch-caddy
    file: /var/lib/docker/containers/${caddy_id}/${caddy_id}-json.log
    attributes:
      logtype: ymatch-caddy
      service: caddy
      environment: ${env_label}
"
  fi
  if [ -n "$db_id" ]; then
    logs_block="${logs_block}  - name: ymatch-db
    file: /var/lib/docker/containers/${db_id}/${db_id}-json.log
    attributes:
      logtype: ymatch-db
      service: postgresql
      environment: ${env_label}
"
  fi

  if [ -z "$logs_block" ]; then
    echo "⚠️  No ymatch containers found; skipping NR log forwarding setup"
    return 0
  fi

  # Write config and restart agent (requires sudo).
  # The heredoc terminator (EOFLOGS) must be on its own line, so we
  # expand ${logs_block} via a separate printf and then append.
  {
    printf 'logs:\n%s' "$logs_block"
  } | sudo tee "$config_file" > /dev/null

  echo "✓ Wrote NR log forwarding config to $config_file"
  sudo systemctl restart newrelic-infra
  echo "✓ Restarted newrelic-infra"
}

# Write a .env file under <dir> for docker compose to consume.
# Reads variable names from the args and writes them in KEY=VALUE form.
# This avoids leaking secrets through `export ...` in the parent shell.
#
# Uses Python for shell-safe quoting so it works the same in bash and zsh.
oci_write_compose_env() {
  local dir="$1"
  shift
  local env_file="$dir/.env"

  : > "$env_file"
  for var in "$@"; do
    # Indirect expansion (POSIX-portable).
    local value
    value=$(eval "printf '%s' \"\${$var:-}\"")
    if [ -n "$value" ]; then
      # shellcheck disable=SC2016
      KEY="$var" VALUE="$value" python3 -c '
import os, shlex
key = os.environ["KEY"]
value = os.environ["VALUE"]
# shlex.quote produces a value safe to source from sh/bash/zsh.
print(f"{key}={shlex.quote(value)}")
' >> "$env_file"
    fi
  done
  echo "Wrote $(wc -l < "$env_file") env vars to $env_file"
}

# Standard env keys written for docker-compose.oci.yml (issue #523).
# Call after PUBLIC_IP / DOMAIN / DUCKDNS_* are set.
# VAPID_* are optional (#179): only written when non-empty.
# X_PROFILE_URL / DISCORD_INVITE_URL are optional (#572): frontend dart-defines.
oci_write_oci_stack_env() {
  local dir="$1"
  oci_write_compose_env "$dir" \
    DB_PASSWORD PUBLIC_IP DOMAIN GIT_HASH IMAGE_TAG \
    STAGING_DOMAIN DUCKDNS_TOKEN DUCKDNS_SUBDOMAIN DUCKDNS_SUBDOMAINS \
    VAPID_PUBLIC_KEY VAPID_PRIVATE_KEY VAPID_SUBJECT \
    X_PROFILE_URL DISCORD_INVITE_URL
}
