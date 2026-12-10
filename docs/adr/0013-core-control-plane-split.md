---
status: accepted
---

# Split the request data plane from the control plane

Tavily Hikari currently serves `/mcp`, `/api/tavily/*`, every admin/user API, the SPA, all
PostgreSQL reads/writes and all background schedulers from one Axum process. That couples request
latency to admin queries and maintenance work, and makes both sides share one restart window. This
ADR separates a data-plane `core` from a `control` plane, with Caddy routing data traffic to an
exact-version core pool and everything else to control. Core owns downstream authentication,
routing, upstream calls, quota-lease consumption and immutable usage events; control owns
PostgreSQL, web/API surfaces, billing authority, records/statistics, schedulers and core fleet
orchestration. Caddy and Docker become executors, not sources of truth.

## Decision

- Add Caddy as the project HTTP edge. `/mcp` and `/api/tavily/*` go to the core pool; `/api/*`,
  `/auth/*`, SPA, static assets and health go to control. `/internal/*` is rejected at the edge.
- Core has no PostgreSQL, no admin/user/recharge/SPA routes and no global schedulers. It receives
  an immutable config snapshot with a hard expiry, keeps an encrypted cache, reserves quota
  leases, calls upstream, appends typed usage events to a private spool, and exposes only
  internal protocol/health/metrics. An active core must be able to start from a still-valid cache
  after a host reboot even when control is not up yet; once the snapshot expires, it must fail
  closed instead of serving stale configuration indefinitely.
- Control is the sole PostgreSQL writer. It generates config revisions, ingests usage batches
  idempotently, maintains the authoritative quota ledger and lease issuance, materializes request
  logs/statistics/alerts, runs all schedulers and reconciles upstream key usage.
- Compose declares PostgreSQL, socket-proxy, control, Caddy and optional Xray; it does not declare
  a permanent core service. Control creates exact-version/digest core containers through Docker
  Engine API, attaches per-instance state directories, and programs Caddy through its Unix admin
  socket.
- Rollout is core-version based: new instances start at weight 0, become eligible only after
  readiness plus applied config, then move through `0 / 10 / 50 / 100` with a minimum dwell.
  Drain sets weight 0, fails readiness, waits for in-flight requests and acknowledged spool, then
  stops. Rollback only changes weights.
- Quota is not approximated: control issues bounded leases from the authoritative ledger for two
  independent scopes, `user` and `token`. A token owned by a user is unlimited at token scope in
  the current business, so only the user scope limits it; an unbound token is limited at token
  scope; when both scopes are limited, both must pass. Core reserves each enabled scope locally and
  requests a lease on cache miss. If control is unreachable and no lease remains, core fails
  closed. A lease that expires without settlement is treated conservatively, never returned
  without evidence.
- Active core containers survive host/Docker daemon reboot and restore persisted data routes in
  Caddy without requiring control liveness. Control reconciles later; planned control maintenance
  must refresh the snapshot expiry to cover the window, and a window longer than the snapshot
  validity stops new data requests.
- The internal contract is versioned independently as protocol v1 and config-schema v1. Core
  declares protocol/schema ranges and features; control renders the newest common schema and
  rejects incompatible instances before they receive traffic.
- Placement is deliberately abstract. The first deployment uses local Docker and local Caddy,
  but the registry stores `placement_id`, `host_id`, `runtime_ref` and `data_endpoint`; edge
  routing uses the endpoint, not container DNS. The baseline control path is core-outbound
  `register`, config pull and heartbeat response; control-to-core push/status/drain/invalidate
  remain optional fast paths, so a remote or NATed core is not blocked. Cross-host transport
  requires TLS/mTLS or a controlled private network, and per-instance state stays host-local.
- Browser-facing `/api/*`, `/mcp`, `/api/tavily/*`, SSE, cookies and static/PWA routes keep their
  current contract. The production SPA bundle does not need business-code changes; only a local
  Vite dev proxy may need separate core/control targets. Any incompatible API change must be
  versioned instead of silently changing the existing frontend contract.

## Consequences

Positive:

- Admin queries, statistics, recharge and maintenance no longer share the request process or
  connection pool with forwarding.
- Control can restart without interrupting established core data streams; core versions can roll
  without taking the whole service down.
- Core cannot reach PostgreSQL, Docker or Caddy admin, reducing the blast radius of a data-plane
  compromise.
- Usage and statistics become an explicit, idempotent event pipeline instead of synchronous
  cross-cutting writes in every request.

Negative:

- Operationally heavier: Caddy, socket-proxy, dynamic core containers, state directories,
  version/deployment state machines and a new internal protocol.
- Core needs a local durable spool and lease journal; disk capacity, replay, encryption and
  pruning become part of the data-plane contract.
- Request records and dashboards become eventually consistent; control must expose freshness and
  handle late/duplicate events.
- Control-plane unavailability can deny quota-cache misses; availability is traded for bounded
  overspend.
- A host reboot without a valid cached snapshot leaves the data plane unavailable until control
  returns; this is intentional fail-closed behavior, not silent stale serving.
- Mixed-version rollouts require capability negotiation, golden fixtures and compatibility tests.

## Rejected alternatives

- Keep one process and optimize SQLite/PostgreSQL access: rejected because it cannot isolate
  restart windows or background maintenance from forwarding latency.
- Let core connect directly to PostgreSQL: rejected because it preserves hot-path database
  coupling, schema coupling and shared contention; control-plane updates would still risk core.
- Give core and control separate databases with dual writes: rejected because billing and request
  facts would need a second consistency protocol without removing the harder failure modes.
- Put control on the synchronous path for every quota check: rejected because control availability
  and latency would become request success conditions; leases keep the authoritative ledger
  without a per-request RPC.
- Use a message queue instead of a local spool: rejected for the single-host deployment because it
  adds a service and credentials without improving the first-phase recovery bound.
- Keep only one active core instance: rejected because it cannot provide zero-downtime version
  canary or rollback; weighted multi-instance cutover is a core requirement.
