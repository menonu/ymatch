# 07 — Deployment view (C4)

How the containers are placed on infrastructure for **local development**,
**staging**, and **production**. Operational steps live in How-To guides; this
section is the map.

C4 deployment maps: [D2](https://d2lang.com/) → SVG in [`diagrams/`](diagrams/).
CI sketch uses Mermaid.

## Production / staging (C4 deployment)

Both run on one OCI Ampere A1 VM ([ADR 0019](../adr/0019-single-instance-on-demand-staging.md)).
Production is always on. Staging is a separate Compose project that is started
on demand and shares only production's Caddy, through the `ymatch_edge` network.

![Deployment — OCI staging / production](diagrams/07-deployment-oci.svg)

Source: [`diagrams/07-deployment-oci.d2`](diagrams/07-deployment-oci.d2)

### Environment matrix

| | Production | Staging |
|--|------------|---------|
| Compose file | `docker-compose.oci.yml` | `docker-compose.staging.yml` |
| Workflow | `deploy-oci.yml` | `deploy-oci-staging.yml` (start / stop) |
| Runs | Always | On demand; stopped daily and after a reboot |
| Resources | Whole VM (1 OCPU / 6 GB, [ADR 0021](../adr/0021-one-core-instance.md)) | Capped at 0.5 CPUs / about 1.1 GB; production goes first when the CPU is busy |
| Public URL | GitHub var `OCI_DOMAIN` | GitHub var `OCI_DOMAIN_STAGING` (503 while stopped) |
| Legacy URL | `https://<prod_ip>.nip.io` → session migrate (#527) → `$DOMAIN` | None |
| Data | Production DB volume | Separate DB volume, kept while stopped |

### Edge routing

```
Internet → Caddy :443
             ├─ $OCI_DOMAIN
             │    ├─ /api/*     → ymatch_backend :3000
             │    ├─ /uploads/* → ymatch_backend (static uploads volume)
             │    └─ /*         → ymatch_frontend (Nginx)
             └─ $OCI_DOMAIN_STAGING
                  └─ same paths → ymatch_staging_* (503 while stopped)
```

### How-to and recovery

| Task | Doc |
|------|-----|
| First-time / full deploy | [OCI deployment](../../how_to/oci_deployment.md) |
| Terraform secrets | [terraform_apply](../../how_to/terraform_apply.md) |
| Secret inventory / lifecycle | [secret_management](../secret_management.md) |
| API keys / SSH recovery | [oci_credentials](../../how_to/oci_credentials.md) |
| Monitoring | [monitoring_setup](../../how_to/monitoring_setup.md) |
| VM loss / key loss lessons | [disaster_recovery](../disaster_recovery.md) |

## Local development (C4 deployment)

![Deployment — local developer machine](diagrams/07-deployment-local.svg)

Source: [`diagrams/07-deployment-local.d2`](diagrams/07-deployment-local.d2)

| Service | Port (default) |
|---------|----------------|
| PostgreSQL | 5432 |
| Backend API | 3000 |
| Flutter web | 8081 |
| pgAdmin | 5050 |

Tutorial: [Developer quickstart](../../tutorials/developer_quickstart.md).

## E2E test stack

Wire-contract e2e uses `docker-compose.e2e.yml` (isolated DB/API) driven by
Flutter tests tagged `e2e`. Guide: [e2e_tests](../../how_to/e2e_tests.md).

## CI/CD sketch

Staging and production use **different triggers**:

Both workflows build the app images on a GitHub-hosted arm64 runner and load them
into Docker on the VM over SSH; the VM does not compile (#603).

```mermaid
flowchart LR
  PR[Pull request] --> CI[ci.yml / coverage / e2e]
  CI --> Main[merge to main]
  Tag[push tag release/X.Y.Z] --> DepP[deploy-oci.yml]
  Manual[workflow_dispatch] --> DepP
  Manual --> DepS[deploy-oci-staging.yml]
  DepS --> StgVM[Staging project, same VM]
  DepP --> ProdVM[Prod VM compose]
```

| Environment | Workflow | When it runs |
|-------------|----------|--------------|
| Staging | `deploy-oci-staging.yml` | Manual `workflow_dispatch` for any ref; stopped manually or by a daily schedule — **not** on merge |
| Production | `deploy-oci.yml` | Push of tag `release/X.Y.Z`, or manual `workflow_dispatch` — **not** every merge to `main` |

Secrets (DB passwords, SSH keys, hosts, New Relic, Discord) live in **GitHub
Secrets** only — never in the repo ([security.md](../security.md)).

## Infrastructure as code

| Module | Purpose |
|--------|---------|
| `terraform/oci` | VCN, VMs, networking for app hosts |
| `terraform/newrelic` | Alerting / monitoring resources |

State and credentials: Object Storage backend + gitignored `terraform.tfvars` /
`.env` — see [terraform_apply](../../how_to/terraform_apply.md).
