# ADR 0019: Single Instance with On-Demand Staging

- **Status**: Accepted (instance size superseded in part by [ADR 0021](0021-one-core-instance.md))
- **Date**: 2026-12-23
- **Supersedes**: None (reverses the separate staging VM from issue #209, which had no ADR)

## Context

Production and staging each had their own Ampere A1 VM (2 OCPU / 12 GB and 1 OCPU / 4 GB). In 2026 Oracle reduced the Always Free A1 allowance from 4 OCPU / 24 GB to 2 OCPU / 12 GB per tenancy. Production alone uses all of it, so the staging VM puts the tenancy over the limit.

Staging was split off in #209 because a shared host let it compete with production for CPU, memory and disk. Most of that came from compiling on the VM, which no longer happens: images are built on GitHub-hosted runners (#603). Staging is also only needed for short checks, typically before a release.

## Decision

1. **One VM.** Production keeps its instance unchanged. The staging instance is retired.

2. **Staging is a separate Compose project, started on demand.** It has its own containers, images, database, uploads and private network. It is started for a chosen ref and stopped by hand; a daily schedule stops it if it was forgotten, and it does not start on boot. Merges no longer deploy it. Stopping keeps its data.

3. **Production's reverse proxy is the only shared component.** It owns ports 80/443 and routes the staging hostname over a dedicated edge network that only the proxy and the staging app containers join. Service names differ between the projects, because Compose publishes them as DNS aliases on shared networks.

4. **Staging has hard CPU and memory limits** and publishes no ports.

5. **Images are named per environment.** The web frontend contains its public URL, so one commit yields different images for production and staging.

## Consequences

**Positive:**

- The deployment fits the free allowance, and there is one host to patch, monitor and hold credentials for.
- Any branch can be checked in a production-like environment before it is merged.

**Negative / costs:**

- Containers are weaker isolation than a separate VM. Code started on staging shares a kernel, a disk and a Docker daemon with production, so only trusted refs may be started.
- OS and Docker upgrades can no longer be tried on staging first.
- Regressions on `main` are not deployed anywhere until someone starts staging.
- A production proxy change affects both environments.

## Alternatives Considered

- **Shrink production and keep two VMs.** Rejected: it permanently takes capacity from production for an environment that is rarely used.
- **Paid capacity or another provider for staging.** Rejected: recurring cost or a second platform to operate, for occasional checks.
- **Staging only on a developer machine or in CI.** Rejected: it would not cover TLS, the real hostname, Web Push or the arm64 images.
- **Same Compose file with a second project name.** Rejected: both would publish the same service aliases and fight over ports 80/443.
