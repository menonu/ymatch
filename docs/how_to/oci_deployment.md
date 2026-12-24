# Deploying ymatch to Oracle Cloud Infrastructure (OCI) — Always Free Tier

This guide deploys the complete ymatch stack (Flutter web frontend, Rust/Axum backend, PostgreSQL) on one OCI ARM Ampere A1 instance using the Always Free tier. Production is always on; staging runs on the same VM on demand, as a separate Compose project. See [ADR 0019](../explanation/adr/0019-single-instance-on-demand-staging.md).

## Architecture

```
Internet → Caddy (443/80, auto-SSL)
               │
               ├─ $OCI_DOMAIN / $OCI_DOMAIN_STAGING (primary FQDN)
               │     ├─ /api/*     → Backend (Rust/Axum, port 3000)
               │     ├─ /uploads/* → Backend (static files)
               │     └─ /*         → Frontend (Nginx, port 80)
               │
               └─ <ip>.nip.io (legacy) → session migrate page (#527) → $DOMAIN
                                    ↓
                              PostgreSQL (port 5432)
```

Public hostnames come from **GitHub Actions repository variables** (not hard-coded in workflows):

| Environment | Instance | OCPUs / Memory | Public FQDN (repo variable) | Deploy workflow |
|-------------|----------|----------------|-----------------------------|-----------------|
| Production | `ymatch-arm-v2` | 1 / 6 GB | `OCI_DOMAIN` | `deploy-oci.yml` |
| Staging | `ymatch-arm-v2` (on demand) | capped at 0.5 / 1.1 GB | `OCI_DOMAIN_STAGING` | `deploy-oci-staging.yml` |

Legacy `https://<ip>.nip.io` serves a **one-shot session migration page** (`caddy/migrate-session.html`, issue #527): it reads the guest UUID from the old origin’s `localStorage` and navigates to `https://$DOMAIN/?restore_uuid=…` so the Flutter app can call the existing restore path. Without a saved UUID it still lands on the new site welcome screen. After a soak period this can be simplified back to a permanent redirect only.

### Recovering a guest session after the DuckDNS cutover

| Situation | What to do |
|-----------|------------|
| Still have a bookmark/tab on `*.nip.io` | Open it once — the migrate page carries the guest UUID to DuckDNS automatically. |
| Already on DuckDNS, lost session | Welcome → **Restore Existing Account** with the master-key UUID (Profile). |
| UUID unknown, never saved | Start as a new guest (old data remains in DB but is not linked to this browser). |

## Cost Analysis (OCI Always Free Tier)

| Resource | Free Tier Limit | Our Usage | Status |
|----------|----------------|-----------|--------|
| A1 Flex ARM (OCPUs) | 2 OCPUs total | 1 OCPU | ✅ FREE |
| A1 Flex ARM (Memory) | 12 GB total | 6 GB | ✅ FREE |
| Boot Volume | 200 GB total | 50 GB | ✅ FREE |
| Object Storage | 20 GB total | DB backups (`ymatch-db-backups`) + tfstate | ✅ FREE |
| Public IPv4 | 2 included (no charge) | 1 IP | ✅ FREE |
| Outbound Data | 10 TB/month | Minimal | ✅ FREE |
| VCN, Subnet, IGW | No charge | — | ✅ FREE |

> **Note**: The A1 quota is shared across the tenancy and was reduced from 4 OCPUs / 24 GB to 2 OCPUs / 12 GB in 2026. The VM uses half of it ([ADR 0021](../explanation/adr/0021-one-core-instance.md)). Changing `instance_ocpus` or `instance_memory_gb` restarts the VM. The other half is left unused on purpose; do not add a second A1 instance.

## Prerequisites

1. **OCI Account**: [Sign up for Oracle Cloud Free Tier](https://www.oracle.com/cloud/free/)
2. **OCI CLI**: Install and configure ([docs](https://docs.oracle.com/en-us/iaas/Content/API/SDKDocs/cliinstall.htm))
3. **Terraform**: v1.5+ installed
4. **SSH Key Pair**: `ssh-keygen -t ed25519 -f ~/.ssh/oci_ymatch`
5. **OCIDs**: Gather the following from OCI Console:
   - **Tenancy OCID**: Profile → Tenancy → OCID
   - **User OCID**: Identity & Security → Users → Your user → OCID
   - **Compartment OCID**: Identity & Security → Compartments → OCID (or use tenancy OCID for root)
6. **API Key**: Profile → API Keys → Add API Key (note the fingerprint and download private key)

## Configuration

### 1. Configure OCI CLI

```bash
oci setup config
# Enter: tenancy OCID, user OCID, region, path to API private key
```

### 2. Create Terraform Variables

```bash
cd terraform/oci

cat > terraform.tfvars << 'EOF'
tenancy_ocid     = "ocid1.tenancy.oc1..xxxx"
user_ocid        = "ocid1.user.oc1..xxxx"
fingerprint      = "xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx:xx"
private_key_path = "~/.oci/oci_api_key.pem"
region           = "ap-tokyo-1"
compartment_ocid = "ocid1.compartment.oc1..xxxx"
ssh_public_key   = "ssh-ed25519 AAAA..."
db_password      = "YourSecureDatabasePassword"

# Optional: Adjust instance size (defaults: 1 OCPU, 6 GB)
# instance_ocpus      = 1
# instance_memory_gb  = 6
# boot_volume_size_gb = 100
EOF
```

> ⚠️ **Do not commit `terraform.tfvars`** — it contains sensitive credentials.

## Deployment

### Step 1: Provision Infrastructure

```bash
cd terraform/oci
terraform init
terraform plan
terraform apply
```

This creates: VCN, subnet, internet gateway, security list, A1 ARM instance.

Terraform will output the **public IP** and SSH command.

### Step 2: Wait for VM Setup

The cloud-init script installs Docker (~2-3 minutes). Check progress:

```bash
ssh -i ~/.ssh/oci_ymatch ubuntu@<PUBLIC_IP>
tail -f /var/log/ymatch-setup.log
# Wait for "ymatch OCI setup complete"
```

### Step 3: Deploy Application

On the VM:
```bash
./scripts/oci_deploy.sh <db_password> [public_ip]
```

Or from your local machine:
```bash
ssh -i ~/.ssh/oci_ymatch ubuntu@<PUBLIC_IP> \
  "cd ~/ymatch && ./scripts/oci_deploy.sh <db_password>"
```

The first build compiles Rust on the VM and took 10-20 minutes on 2 OCPUs; expect longer on one. Subsequent rebuilds are much faster thanks to Docker layer caching.

### Step 4: Verify

```bash
# Backend health (primary hostname from repo variable OCI_DOMAIN)
curl -s "https://${OCI_DOMAIN}/api/v1/events"

# Frontend
curl -s -o /dev/null -w "%{http_code}" "https://${OCI_DOMAIN}/"

# Legacy nip.io still works and should 301 → $DOMAIN
curl -sI "https://<PUBLIC_IP>.nip.io/" | head -n1
```

## Redeployment (After Code Changes)

### Via GitHub Actions (normal path)

`deploy-oci-staging.yml` and `deploy-oci.yml` build the backend and frontend
images on a GitHub-hosted **arm64 runner**, load them into Docker on the VM over
SSH, and start them with `--no-build` (issue #603). Nothing is compiled on the
VM. Images are tagged with the full commit SHA; the current and the previous
version are kept.

To roll back the app to the previous version, on the VM:

```bash
docker image ls ymatch-backend    # find the previous tag
cd ~/ymatch
sed -i 's/^IMAGE_TAG=.*/IMAGE_TAG=<previous-sha>/' .env
docker compose --env-file .env -f docker-compose.oci.yml up -d --no-build backend frontend
```

This does not revert database migrations. If the newer version added one, the
older backend may refuse to start; roll forward instead.

### Staging (on demand)

```bash
# Build a branch or tag and start staging with it
gh workflow run deploy-oci-staging.yml --ref <branch-or-tag> -f action=start

# Stop it when you are done
gh workflow run deploy-oci-staging.yml -f action=stop
```

Staging is not deployed on merge. It is stopped every day at 17:30 UTC
(02:30 JST) and does not come back after a reboot. Stopping keeps its database
and uploads; the hostname returns 503 while it is stopped.

**Switching between refs with different migrations.** The database is kept, so
after running a branch that adds a migration, a ref without it (such as `main`)
cannot start: the workflow fails with a migration error. Reset staging's data,
then start again. On the VM:

```bash
docker compose -p ymatch-staging down --volumes   # -p is required
```

Do not start staging while the weekly **OS Update** workflow runs (Mon 19:30
UTC): a Docker upgrade or reboot would interrupt it.

### Building on the VM

The scripts below build **on the VM** and are a fallback for when Actions is
unavailable. They tag their images `:local`. A build has no CPU limit, so on the
one-core VM it takes longer and can slow the live site.

### Backend Only

On the VM:
```bash
cd ~/ymatch && ./scripts/oci_redeploy_backend.sh
```

### Frontend Only

On the VM:
```bash
cd ~/ymatch && ./scripts/oci_redeploy_frontend.sh
```

### Full Stack

On the VM use the deploy scripts (they prune BuildKit cache around the
build — issue #581). Do not `docker compose … up -d --build` on the 50 GB
boot volume; that pattern is what filled the disk.

```bash
cd ~/ymatch && ./scripts/oci_deploy_production.sh   # production
```

## Moving Staging onto the Production VM (one-time, #605)

The old staging VM keeps claiming the staging DNS name through its DuckDNS
sidecar, so stop it before production takes the name over.

1. Export anything you need from the old staging database.
2. On the old staging VM: `docker compose --profile ddns -f docker-compose.oci.yml down`.
3. Deploy production (`deploy-oci.yml`). This creates the `ymatch_edge` network,
   adds the staging route to Caddy, and moves the staging DNS record to this VM.
4. Run `task tf:newrelic:plan` and `task tf:newrelic:apply`, so that the
   container-count alert ignores staging containers.
5. Check production, then start staging (`action=start`) and check it.
6. Remove `ssh_public_key_staging`, `nr_display_name_staging` and
   `staging_instance_*` from `terraform.tfvars`, and run `task tf:oci:plan`. It
   must destroy **only** `oci_core_instance.ymatch_staging` (and replace the
   DuckDNS `null_resource`). Then apply. This deletes the old VM and its disk.
7. Delete the unused secrets `OCI_STAGING_VM_HOST` and `OCI_STAGING_SSH_PRIVATE_KEY`.

## Management

### SSH Access
```bash
ssh -i ~/.ssh/oci_ymatch ubuntu@<PUBLIC_IP>
```

### View Logs
```bash
docker compose -f docker-compose.oci.yml logs -f           # All services
docker compose -f docker-compose.oci.yml logs -f backend    # Backend only
```

### Database Access
```bash
docker exec -it ymatch_db psql -U ymatch_user -d ymatch
```

### Service Status
```bash
docker compose -f docker-compose.oci.yml ps
```

### Restart Services
```bash
docker compose -f docker-compose.oci.yml restart backend
```

### Check Disk Usage
```bash
df -h /
docker system df
```

CI deploys do not build on the VM (#603). A manual on-VM
`docker compose build` accumulates BuildKit cache in containerd
snapshots (the 50 GB Always Free boot volume tripped **High Disk Usage
(>80%)** at ~30 GB of reclaimable cache — issue #581). Full-stack and
redeploy scripts call `oci_prune_build_cache` before compile and after
`up`, keeping 8 GB of LRU cache (`OCI_BUILD_CACHE_KEEP` overrides).

Container `json-file` logs are capped in `docker-compose.oci.yml`
(`max-size: 10m`, `max-file: 3`). Recreate containers (normal deploy)
for the logging options to take effect on already-running services.

Manual reclaim (do **not** `docker system prune --volumes` — that
deletes `ymatch_pg_data` / `ymatch_uploads`):

```bash
docker builder prune --all --force --keep-storage=8GB
docker system df
```

### OS Package & Security Updates

The VM is patched by two layers (issue #592):

| Layer | When | What | Reboot |
|-------|------|------|--------|
| `unattended-upgrades` (on host) | Daily (`apt-daily-upgrade.timer`) | Ubuntu security + ESM pockets only; Docker Engine / containerd **blacklisted** so `dockerd` never restarts unattended | Never |
| **OS Update** workflow (`.github/workflows/os-update.yml`) | Weekly, Mon 19:30 UTC (Tue 04:30 JST) | `apt-get full-upgrade` incl. Docker, autoremove | Only if `/var/run/reboot-required` |

Both layers run `scripts/oci_os_update.sh`, which the workflow pipes to the VM
over SSH (`sudo bash -s`), so the host never runs a stale checkout. Every
non-`check` run re-installs the managed config
(`/etc/apt/apt.conf.d/20auto-upgrades`, `52ymatch-unattended-upgrades`), so
new or recreated VMs pick it up on the first workflow run.
Containers use `restart: unless-stopped` and come back after a reboot; the
workflow then waits for SSH and checks `https://$DOMAIN/api/v1/system/status`.
Expect roughly 1–3 minutes of downtime per host when a reboot or Docker
upgrade happens.

**Manual run:** Actions → **OS Update** → *Run workflow*, or:

```bash
# Dry run: list pending upgrades (only refreshes package lists)
gh workflow run os-update.yml -f mode=check -f reboot=never

# Urgent security fix
gh workflow run os-update.yml -f mode=security -f reboot=if-required
```

| Input | Values | Default |
|-------|--------|---------|
| `mode` | `check` (read-only except refreshing package lists) · `security` · `full` | `full` |
| `reboot` | `if-required` · `never` · `always` | `if-required` |

There is no separate machine to try upgrades on first. A running staging stack
is stopped by a reboot or a Docker upgrade; start it again if you need it.

The job summary lists pending packages and reboot status. The run posts an
`OsUpdate` event to New Relic, and failures alert Discord through
`notify-main-failure.yml`. The job joins the
`deploy-production` concurrency group, so it never overlaps a production deploy. It
waits instead. One caveat: GitHub keeps only one *pending* run per group, and
a newer run replaces it. A deploy queued behind a running deploy can be
displaced by an OS update, and a queued OS update can be displaced by a deploy.
A cancelled OS Update run alerts Discord; re-run whichever run was displaced.

On the VM:

```bash
sudo unattended-upgrade --dry-run -d | head -20    # effective origins + blacklist
cat /var/log/unattended-upgrades/unattended-upgrades.log
cat /var/run/reboot-required 2>/dev/null || echo "no reboot pending"
```

## GitHub Secrets Management

> **Broader map:** local Terraform `.env`, GitHub Secrets, remote state,
> and future Vault are different stores — see
> [Secret Management](../explanation/secret_management.md) (#530).

CI/CD workflows (`.github/workflows/deploy-oci.yml` for production and `deploy-oci-staging.yml` for staging) read several OCI-related values from GitHub Secrets. Both target the same VM and share its host and SSH-key secrets. You must update these whenever the underlying credential changes — most commonly when a VM is recreated and gets a new public IP.

### Secrets Reference

| Name | Kind | Used by | When to update |
|------|------|---------|----------------|
| `OCI_VM_HOST` | secret | `deploy-oci.yml`, `deploy-oci-staging.yml`, `os-update.yml`, `db-backup.yml` | **Every time the production VM's public IP changes** (recreates via Terraform). May be the raw IP or the same FQDN as `OCI_DOMAIN` once DNS is live. |
| `OCI_SSH_PRIVATE_KEY` | secret | `deploy-oci.yml`, `deploy-oci-staging.yml`, `os-update.yml`, `db-backup.yml` | When the production SSH key pair is rotated |
| `OCI_DB_PASSWORD` | secret | `deploy-oci.yml` (production) | When the production database password changes |
| `OCI_STAGING_DB_PASSWORD` | secret | `deploy-oci-staging.yml` (staging) | When the staging database password changes |
| `VAPID_PUBLIC_KEY` | secret | `deploy-oci.yml` → host `VAPID_PUBLIC_KEY` | When production Web Push keys rotate (#179) |
| `VAPID_PRIVATE_KEY` | secret | `deploy-oci.yml` → host `VAPID_PRIVATE_KEY` | Same pair as public; **server-only** |
| `VAPID_SUBJECT` | secret | `deploy-oci.yml` → host `VAPID_SUBJECT` | Contact URI (`mailto:` or `https:`); optional but recommended |
| `VAPID_PUBLIC_KEY_STAGING` | secret | `deploy-oci-staging.yml` → host `VAPID_PUBLIC_KEY` | When staging Web Push application-server keys rotate (#179) |
| `VAPID_PRIVATE_KEY_STAGING` | secret | `deploy-oci-staging.yml` → host `VAPID_PRIVATE_KEY` | Same pair as public; **server-only** |
| `VAPID_SUBJECT_STAGING` | secret | `deploy-oci-staging.yml` → host `VAPID_SUBJECT` | Contact URI (`mailto:` or `https:`); optional but recommended |
| `DUCKDNS_TOKEN` | secret | `deploy-oci.yml` | When the DuckDNS account token is rotated (issue #523) |
| `X_PROFILE_URL` | secret | `deploy-oci.yml`, `deploy-oci-staging.yml` → frontend `--dart-define` | When the official X profile URL changes (#572). Public once baked into `main.dart.js`. |
| `DISCORD_INVITE_URL` | secret | `deploy-oci.yml`, `deploy-oci-staging.yml` → frontend `--dart-define` | When the Discord invite is rotated (#572). Public once baked into `main.dart.js`. |
| `OCI_DOMAIN` | **variable** | `deploy-oci.yml` | When the production public FQDN changes (e.g. `app.example.duckdns.org`) |
| `OCI_DOMAIN_STAGING` | **variable** | `deploy-oci-staging.yml`, `deploy-oci.yml` (Caddy route) | When the staging public FQDN changes |
| `OCI_CLI_USER` | `db-backup.yml` | When the least-privilege `ymatch-db-backup` user changes |
| `OCI_CLI_TENANCY` | `db-backup.yml` | When the tenancy OCID changes (rare) |
| `OCI_CLI_FINGERPRINT` | `db-backup.yml` | When the backup user’s API key is rotated |
| `OCI_CLI_KEY_CONTENT_B64` | `db-backup.yml` | Base64 of the backup user’s PEM API key (single source of truth) |
| `OCI_CLI_REGION` | `db-backup.yml` | When the home region for Object Storage changes |
| `NEW_RELIC_LICENSE_KEY` | NR deployment / backup report | When the NR license is rotated |
| `NEW_RELIC_ACCOUNT_ID` | NR deployment / backup report | When the NR account changes |

> **Note:** `GCP_SA_KEY` is **retired** for backups (#383). Database dumps are uploaded to OCI Object Storage (`ymatch-db-backups`), not GCS.

The workflows also use the automatic `GITHUB_TOKEN` (not a secret) to clone the repo over HTTPS.

### Update Procedure

The simplest way is to set each secret individually with `gh secret set`. The recommended pattern uses a `.env` file to avoid leaking values in shell history:

```bash
# Create a throwaway file (do not commit it; add to .gitignore if reused)
cat > /tmp/oci-secrets.env <<'EOF'
OCI_VM_HOST=<redacted>
OCI_SSH_PRIVATE_KEY=/home/you/.ssh/oci_ymatch_v2
OCI_DB_PASSWORD=ymatch_oci_prod_2026
OCI_STAGING_DB_PASSWORD=ymatch_oci_staging_2026
EOF

# Source the values into the current shell
set -a
source /tmp/oci-secrets.env
set +a

# Update each secret
gh auth status > /dev/null || { echo "Run 'gh auth login' first"; exit 1; }

gh secret set OCI_VM_HOST --body "$OCI_VM_HOST"
gh secret set OCI_SSH_PRIVATE_KEY < "$OCI_SSH_PRIVATE_KEY"
gh secret set OCI_DB_PASSWORD --body "$OCI_DB_PASSWORD"
gh secret set OCI_STAGING_DB_PASSWORD --body "$OCI_STAGING_DB_PASSWORD"

# Web Push VAPID (#179) — URL-safe base64 keys from
# `npx web-push generate-vapid-keys`; subject is mailto: or https: contact URI.
# Prefer separate key pairs for production and staging.
# gh secret set VAPID_PUBLIC_KEY --body "$VAPID_PUBLIC_KEY"
# gh secret set VAPID_PRIVATE_KEY --body "$VAPID_PRIVATE_KEY"
# gh secret set VAPID_SUBJECT --body "$VAPID_SUBJECT"
# gh secret set VAPID_PUBLIC_KEY_STAGING --body "$VAPID_PUBLIC_KEY_STAGING"
# gh secret set VAPID_PRIVATE_KEY_STAGING --body "$VAPID_PRIVATE_KEY_STAGING"
# gh secret set VAPID_SUBJECT_STAGING --body "$VAPID_SUBJECT_STAGING"

# Community card (#572) — public once baked into the Flutter JS bundle.
# gh secret set X_PROFILE_URL --body "$X_PROFILE_URL"
# gh secret set DISCORD_INVITE_URL --body "$DISCORD_INVITE_URL"

# Clean up
shred -u /tmp/oci-secrets.env
```

For a **single-value update** (the most common case after a VM recreate):

```bash
# Just the new IP — only the relevant host secret changes in a typical recreate
gh secret set OCI_VM_HOST --body "<redacted>"          # production

# Verify (the value is not echoed, only the metadata)
gh secret list
```

### When a VM is Recreated

Terraform may assign a **different public IP** when an instance is destroyed and recreated (observed in issue #148).

With DuckDNS (issue #523):

1. `task tf:oci:apply` (or `terraform apply`) runs `null_resource.duckdns_*` and updates the A record to the new IP (requires `duckdns_domain` / `duckdns_domain_staging` in `terraform.tfvars` + `TF_VAR_duckdns_token`).
2. The optional `linuxserver/duckdns` sidecar (compose profile `ddns`) also keeps the A record fresh after deploy.
   Deploy scripts do **not** call the DuckDNS API themselves, so a DuckDNS outage never blocks a release (issue #586).
3. If `OCI_VM_HOST` still stores the **raw IP**, update it after apply. Prefer storing the same FQDN as `OCI_DOMAIN` so SSH targets stay stable.

```bash
# After terraform apply, confirm DNS + IPs
cd terraform/oci
terraform output instance_v2_public_ip            # production
terraform output app_url                          # https://$OCI_DOMAIN when configured
dig +short "$(gh variable get OCI_DOMAIN)"

# Repo variables (non-secret FQDNs) — set once, change only if hostname changes
gh variable set OCI_DOMAIN --body "YOUR_PROD_FQDN"
gh variable set OCI_DOMAIN_STAGING --body "YOUR_STAGING_FQDN"

# Only needed if secrets still hold the raw IP (not the DuckDNS hostname)
gh secret set OCI_VM_HOST --body "<redacted>"          # production
```

The SSH key secrets do **not** need to change on a recreate if the Terraform `ssh_public_key_v2` variable is unchanged — the new instance is provisioned with the same public key.

> **Future work**: A `scripts/update_oci_secrets.sh` helper was discussed (issue #139) but rejected in favor of documenting the manual procedure. The `gh secret set` invocation is short enough that a wrapper script adds little value, and the manual flow keeps the operation visible.

### When an SSH Key is Rotated

```bash
# 1. Generate new key
ssh-keygen -t ed25519 -C "ymatch-oci-v3" -f ~/.ssh/oci_ymatch_v3
# Save the public key to your password manager

# 2. Add the new public key to terraform.tfvars
#    (ssh_public_key_v2 = "ssh-ed25519 AAAA... ymatch-oci-v3")

# 3. Run terraform apply to add the new public key to the VM
cd terraform/oci
terraform apply

# 4. Update the GitHub secret
gh secret set OCI_SSH_PRIVATE_KEY < ~/.ssh/oci_ymatch_v3

# 5. Verify the new key works
ssh -i ~/.ssh/oci_ymatch_v3 ubuntu@$(terraform output -raw instance_v2_public_ip) "echo OK"

# 6. Remove the old public key from the VM (manual edit of ~/.ssh/authorized_keys)
```

### Security Notes

- **Never paste secrets in chat, emails, or unencrypted files.** `gh secret set` reads from a file (via shell redirection) or `--body` arg.
- **Do not log secret values.** Avoid `echo "$OCI_DB_PASSWORD"` in scripts; `set -x` is especially dangerous.
- **Audit regularly**: `gh secret list` shows all secrets and their last update time. Remove any you don't recognize.
- **Use `~/.netrc` or `gh auth login`** so `gh` works without re-authentication.

## Image Storage

On OCI, images use **local storage** only (`UPLOAD_DIR`, volume `uploads`):
- Stored in Docker volume `uploads`
- Served at `https://$OCI_DOMAIN/uploads/<uuid>.<ext>` (staging: `$OCI_DOMAIN_STAGING`)
- Caddy proxies `/uploads/*` to the backend

Compose may still set `IMAGE_STORAGE=local` for clarity; other values are
ignored (Firebase/GCS image storage was removed — #458).

## Differences from GCP Deployment

| Aspect | GCP | OCI |
|--------|-----|-----|
| Backend | Cloud Run (serverless) | Docker on ARM VM |
| Frontend | Firebase Hosting (CDN) | Nginx on same VM |
| Database | Docker on e2-micro VM | Docker on same ARM VM |
| SSL | Managed by Cloud Run/Firebase | Caddy + Let's Encrypt (DuckDNS; nip.io redirects) |
| Image Storage | GCS bucket | Local Docker volume |
| DB backups | GCS (retired, #383) | Object Storage `ymatch-db-backups` |
| Auto-scaling | Yes (Cloud Run) | No (single VM) |
| Cost | Free tier (multiple services) | Free tier (VMs + Object Storage) |
| Public IP | Removed to save $3.60/mo | Included free |

## Teardown

**Danger:** `terraform/oci` manages **both** compute (VMs) **and** the off-VM
backup bucket (`ymatch-db-backups`).

`lifecycle.prevent_destroy = true` is set **only on the bucket**. A full
`terraform destroy` will still destroy VMs, networking, the object lifecycle
policy, and the `ymatch-db-backup` upload IAM user/group/policy, then **fail**
when it tries to destroy the bucket. That is **not** a no-op: automation and
compute can already be gone while objects remain without rotation or upload
credentials.

Always prefer **targeted** destroy for compute (section 2). Download dumps
first (section 1) before any destroy that could touch Object Storage or backup
automation.

### 1. Download backups before any destroy that could touch Object Storage

```bash
NS="$(oci os ns get --query data --raw-output)"
oci os object list --namespace "$NS" --bucket-name ymatch-db-backups --all
# Pull what you need, e.g.:
oci os object get \
  --namespace "$NS" \
  --bucket-name ymatch-db-backups \
  --name daily/ymatch-YYYY-MM-DD.sql.gz \
  --file backup.sql.gz
```

### 2. Destroy compute only (keep Object Storage backups)

Use targeted destroy for VMs/network if you intend to keep dumps:

```bash
cd terraform/oci
# Example — adjust targets to the resources you intend to remove
terraform destroy \
  -target=oci_core_instance.ymatch_v2
```

### 3. Intentionally retire the backup bucket

1. Download remaining objects (step 1).
2. Remove the `lifecycle { prevent_destroy = true }` block from
   `oci_objectstorage_bucket.db_backups` in `backup.tf`.
3. `terraform apply` (accept the lifecycle change).
4. `terraform destroy -target=oci_objectstorage_bucket.db_backups` (and related
   lifecycle policy / upload IAM if retiring the whole feature).

### 4. Full stack destroy (after step 3)

```bash
cd terraform/oci
terraform destroy
```

This removes VMs, VCN, subnet, internet gateway, security list, **and** (once
unlocked) the backup bucket, lifecycle policy, and backup IAM user/group/policies.

> **Note**: Boot volumes and their data are destroyed with the instances. Prefer
> Object Storage dumps for recovery — see
> [monitoring_setup.md](./monitoring_setup.md#5-database-backup-monitoring).

## Database backups (Object Storage)

Daily backups run via `.github/workflows/db-backup.yml`: SSH to production → `pg_dump | gzip` →
upload to bucket **`ymatch-db-backups`** (Terraform: `terraform/oci/backup.tf`). Lifecycle rules
delete `daily/` after 7 days, `weekly/` after 28 days, and `monthly/` after 90 days.

### One-time setup of OCI CLI secrets for the backup workflow

Use the **least-privilege** `ymatch-db-backup` user created by Terraform (not the
Terraform admin API key). After `terraform apply`:

```bash
cd terraform/oci
USER_OCID="$(terraform output -raw db_backup_user_ocid)"
TENANCY="$(grep '^tenancy_ocid' terraform.tfvars | cut -d'"' -f2)"
REGION="$(grep '^region' terraform.tfvars | head -1 | cut -d'"' -f2)"

# Generate a dedicated RSA key for this user only
openssl genrsa -out ~/.oci/ymatch_db_backup.pem 2048
chmod 600 ~/.oci/ymatch_db_backup.pem
openssl rsa -pubout -in ~/.oci/ymatch_db_backup.pem \
  -out ~/.oci/ymatch_db_backup_public.pem

# Upload the public key (Console: Identity → Users → ymatch-db-backup → API Keys)
# or via CLI:
oci iam user api-key upload \
  --user-id "$USER_OCID" \
  --key-file ~/.oci/ymatch_db_backup_public.pem
# Note the fingerprint from the command output / Console

gh secret set OCI_CLI_USER --body "$USER_OCID"
gh secret set OCI_CLI_TENANCY --body "$TENANCY"
gh secret set OCI_CLI_FINGERPRINT --body "<fingerprint-from-upload>"
gh secret set OCI_CLI_REGION --body "$REGION"
# Single key secret (base64 PEM — reliable multiline handling in Actions)
base64 -w0 ~/.oci/ymatch_db_backup.pem | gh secret set OCI_CLI_KEY_CONTENT_B64
# Optional cleanup if an older raw-PEM secret was ever set:
# gh secret delete OCI_CLI_KEY_CONTENT 2>/dev/null || true
```

The group policy only allows `read buckets` plus object
create/overwrite/inspect/read on `ymatch-db-backups` (no `OBJECT_DELETE`).
Lifecycle expiry deletes use the Object Storage **service** principal, not CI.

After the first successful run, confirm the object exists:

```bash
NS="$(oci os ns get --query data --raw-output)"
oci os object head \
  --namespace "$NS" \
  --bucket-name ymatch-db-backups \
  --name daily/ymatch-YYYY-MM-DD.sql.gz
```
