# 04 — Solution strategy

High-level technology and design choices. Decisions with lasting impact are
recorded as ADRs; this page is the map, not the full rationale.

## Technology choices

| Layer | Choice | Why (short) |
|-------|--------|-------------|
| Backend language | **Rust** (Axum, SQLx, Tokio) | Strong typing, async performance, safe concurrency for a small API service. |
| Database | **PostgreSQL 16** | Relational integrity for inventory, matches, RBAC; mature ops story. |
| API style | **JSON REST** + **protobuf** models | Simple HTTP for Flutter; shared schema via `proto/models.proto`. |
| Frontend | **Flutter** (Riverpod, GoRouter) | One codebase for web (prod) and mobile targets; reactive UI state. |
| Edge / TLS | **Caddy** + DuckDNS (+ nip.io redirect) | Stable hostname with automatic HTTPS; legacy nip.io URLs permanently redirect (issue #523). |
| Packaging | **Docker Compose** on one VM | Matches operational capacity; staging runs on demand next to production. |
| IaC | **Terraform** (OCI + New Relic modules) | Reproducible VMs/network; secrets via TF_VAR / gitignored tfvars. |

## Architectural patterns

### Backend layering

```
HTTP handlers  →  access control + domain services (e.g. trade lifecycle)
               →  domain persistence (SQL)
               →  PostgreSQL
```

**Target shape** (most product paths):

- **Handlers** parse input, apply entry gates, map results — prefer no domain SQL.
- **Persistence** owns SQL per domain (concrete repository modules; transactional
  methods use a shared executor pattern).
- **Services** own multi-step rules (active/ban gate, RBAC checks, trade
  negotiation and inventory apply).

**Layering status:** handlers parse/gate/map; services own multi-step
transactions (event/group ownership, match lifecycle); repositories own
domain SQL — including matcher discovery/insert/rematch on
[`MatchRepository`](../../../backend/src/repositories/match_/mod.rs) and global
search merch on [`MerchandiseRepository::search`](../../../backend/src/repositories/merch.rs).
`MatchRepository` is split by cohesion into `read` / `write` / `capacity` /
`matcher` submodules under `repositories/match_/` (public API unchanged).
See #497 for the layering completion work.

See [05 — Building blocks](05-building-blocks.md) for the conceptual module map
(not a source-tree listing).

### Frontend layering

```
Screens / navigation  →  app state  →  API client  →  Backend
```

- **App state** holds session and async catalog/trade data and drives mutations.
- **API client** speaks HTTPS JSON using shared protobuf wire shapes.

### Domain strategies (see ADRs)

| Topic | Strategy | ADR |
|-------|----------|-----|
| Match scope | One match = one item group within an event | [0001](../adr/0001-match-scoped-to-item-group.md) |
| Negotiation | Alternating propose/counter; accept only if balanced | [0002](../adr/0002-negotiation-state-machine.md) |
| JP font size | Subset WOFF2 committed; avoid full TTF download friction | [0003](../adr/0003-subset-woff2-japanese-font.md) |
| Authorization | RBAC roles/permissions global + event scopes | [0004](../adr/0004-rbac-permission-model.md) |
| Merch create | Gated by `merch.create` (curated catalog) | [0005](../adr/0005-merch-create-permission.md) |
| User.role field | Derived from `user_roles` at read time | [0006](../adr/0006-derive-user-role-from-user-roles.md) |
| Apply HAVE | Default: giver HAVE− on apply; opt-out flag | [0009](../adr/0009-apply-inventory-decrements-giver-have.md) |
| Apply WANT | Receiver WANT− on apply (clamp ≥ 0; no skip) | [0017](../adr/0017-apply-inventory-decrements-receiver-want.md) |
| Capacity cancel | Zero mutual TRADE∩WANT → system CANCELLED | [0010](../adr/0010-inventory-mutual-capacity-invalidation.md) |
| Trade capacity | Giver TRADE gates offer/accept/apply; HAVE optional | [0014](../adr/0014-fail-closed-inventory-apply.md) |

Canonical narrative for **HAVE / WANT / TRADE** roles and gates:
[06 — Runtime → Inventory status semantics](06-runtime.md#inventory-status-semantics).

## Matching strategy

A **background task** in the API process (`matching_job`) runs
`matching::run_matching_algorithm`, one pass at a time:

1. `list_match_candidates` finds, in one set-based query, every pair and group
   with a mutual TRADE/WANT edge (live merch, non-banned users, non-empty group)
   and no active or COMPLETED match. Pairs come oldest WANT first.
2. For each result, `insert_pending` or `reopen_terminal` (ADR 0012), then
   best-effort notify unless the match was `REJECTED` (ADR 0020).

The number of queries needed to find candidates is constant, but the work is
not: the query joins every WANT with every TRADE of the same item, so its cost
grows with the square of the users per item. PostgreSQL limits the memory of
each sort or hash step (`work_mem`, `hash_mem_multiplier`) and spills larger ones
to temporary disk.

Matching shares one small VM with the API, so its share of the CPU is limited
(#610):

- After a pass, the job waits for `MATCHING_INTERVAL_SECONDS` (default 30) or 20
  times as long as the pass took, whichever is longer. A pass is
  therefore running at most about 5% of the time. When the data grows, new
  matches appear later instead of slowing the API down.
- PostgreSQL cancels a candidate query after 30 seconds. The pass is logged as
  failed and the next one runs as usual.

A failed pass counts too: after a cancelled query, or a pass that waited for an
unavailable database, the next one can be about 10 minutes away.

At `RUST_LOG=info` the job logs passes that changed something, passes that
stretched the wait, failures, and an hourly summary with the average and longest
pass. Other passes are logged at `debug`.

Only **TRADE** and **WANT** participate in matching. **HAVE** is ignored by the
matcher (optional ownership bookkeeping — see [inventory semantics](06-runtime.md#inventory-status-semantics)).

Negotiation and inventory effects are **not** in the matcher — they live in
`MatchLifecycleService` after users act (see [06 — Runtime](06-runtime.md)).

## Image strategy

`ImageStorage` trait with a single supported backend today:

| Backend | Implementation | Used for |
|---------|----------------|----------|
| Local files (only) | Files under `UPLOAD_DIR`, served as `/uploads/...` | Dev + current prod/staging |

A former Firebase/GCS path was removed (#458). The trait is kept so a future
object-store backend can plug in without changing the image HTTP API.

## Auth strategy

There is **no JWT / bearer session** today. Identity is **client-asserted**:

- **Guest sessions** via device UUID (`POST /api/v1/auth/guest`) return a `User`
  JSON body (low-friction entry).
- **Registered users** sign up / log in with password; handlers also return
  `User` JSON only.
- The Flutter client stores the user (e.g. local preferences) and passes
  **`user_id`** (body or query) on subsequent mutations/reads.
- **Privileged catalog/admin paths** (events, merch, groups, admin, …) typically
  call the active/ban gate then RBAC permission checks.
- **Trade / inventory paths** usually gate on **match participation** or ownership
  inside the lifecycle/persistence logic, not the full ban+RBAC sequence on every
  call.
- Admin UI is gated on an elevated global role derived for the wire `User.role`
  field ([ADR 0006](../adr/0006-derive-user-role-from-user-roles.md)).

This is **not** cryptographic session authentication: any client that can guess
or supply another user's id can attempt their actions until participation/RBAC/ban
checks reject them. Treat stronger authn as a future hardening item if the threat
model requires it. Wire shapes: [API spec](../../reference/api_spec.md).
