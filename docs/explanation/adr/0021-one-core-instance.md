# ADR 0021: Run the Instance on One Core

- **Status**: Accepted
- **Date**: 2026-12-24
- **Supersedes**: Partial supersession of [ADR 0019](0019-single-instance-on-demand-staging.md) (only "production keeps its instance unchanged"; one VM with on-demand staging is unchanged)
- **Related**: Originating issue: [#617](https://github.com/menonu/ymatch/issues/617).

## Context

ADR 0019 left production on 2 OCPU / 12 GB, the whole Always Free A1 allowance. Oracle has already halved that allowance once.

The VM needs far less. Over 14 days it used 2.3% of its CPU on average and about 0.8 GB of memory. In normal operation, two things could occupy a core for longer. Both have since been limited:

- The periodic matcher takes milliseconds per pass at the current size and runs at most about 5% of the time however much data there is (#607, #610).
- Staging is capped at 0.5 cores and has the lowest CPU weight, so it yields to production (#615).

Expected growth is at most 10 to 20 times the current load.

## Decision

The VM runs with **1 OCPU and 6 GB of memory**, half of the free allowance. Its disk and network do not change.

The other half stays unused. It is not a reason to add a second VM; ADR 0019 still applies.

## Consequences

**Positive:**

- The deployment still fits if the free allowance is halved again.
- Performance problems show up while the load is small, instead of being hidden by spare capacity.

**Negative / costs:**

- One busy process can delay everything else. New background work needs its own limit, as the matcher and staging have.
- The fallback of building the images on the VM, for when GitHub Actions is unavailable, has no CPU limit. On one core it takes longer and can slow the live site. This is accepted for an emergency path.
- Changing the size restarts the VM, a few minutes of downtime. This applies to going back to 2 OCPU as well.

## Alternatives Considered

- **Keep 2 OCPU / 12 GB.** Rejected: almost all of it is idle, and the deployment depends on an allowance that has already shrunk.
- **1 OCPU / 12 GB.** Rejected: the VM uses about 0.8 GB and staging is capped at about 1.1 GB, so 6 GB already leaves room for the page cache and growth.
- **Limit production's containers instead of resizing.** Rejected: it would not reduce what is taken from the allowance.
