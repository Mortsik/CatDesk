# Shared workspace router (port of upstream v0.10 router)

Date: 2026-12-14 · Bead: catdesk-7cb.2 · Upstream reference: Xeift/CatDesk @ 7c594c83
(`src/workspace_router.rs`, `src/file_lock.rs`, `src/router_log.rs`, router parts of
`server.rs`/`main.rs`/`mcp.rs`; commits fe76eac8 … 5f3395a1).

## Goal

One public endpoint (the tunnel → `127.0.0.1:3200`) serves several CatDesk processes at once —
e.g. a read-write worker on `~/dev` and a read-only or browser-only worker on another root —
behind one ChatGPT connector. Each ChatGPT session is bound to one worker; inside it the worker
keeps everything it does today (projects, jobs, result store, instruction gate).

## Layers

| Layer | Picks | Owner | State |
|---|---|---|---|
| Router | **worker instance** per ChatGPT session | router process | registry file + router memory |
| Worker | **project** inside its workspace per session (2026-09-20 design) | existing CatDesk | worker memory, unchanged |

The router never reads tool arguments and never widens a worker's path boundary.

## Processes

- **Router**: same binary, `catdesk --router` (internal flag, no TUI), binds `127.0.0.1:3200`.
  With ngrok it owns the tunnel; with Cloudflare the tunnel stays the external systemd unit.
- **Worker**: today's TUI process. In shared mode it takes the router start lock, starts the router
  if `GET /{slug}` on 3200 does not return a router identity, reserves a port in 3201–3299,
  registers, then heartbeats every 5 s.
- **Router exit**: no live worker heartbeat for 30 s, decided under the start lock (upstream).
  A worker whose router probe fails restarts it under the same lock.
- **Opt-in**: config `sharedRouter` (default **false**) — with false, or with `PORT` set, the
  process is exactly today's standalone CatDesk and touches no router state. The default flips
  only after 7 days of operator use with `sharedRouter = true` show no `worker_unavailable` /
  routing errors other than selection timeouts in `connections.jsonl` (follow-up bead).

## Identities

- **Worker instance**: `instanceId` = random UUID per worker process start. Registry entry
  `{instanceId, workspace (canonical), port, pid, startedAtMs}`. Health identity
  (`GET /{slug}`) returns `instanceId`; every forwarded request carries
  `X-CatDesk-Instance: <instanceId>` and the worker answers 409 -32044 `WorkspaceInstanceMismatch`
  to any other value — a reused port can never receive another instance's traffic.
- **One worker per canonical workspace**: registration fails while a Live or Uncertain instance
  holds the same `fs::canonicalize`d root (symlinked spellings included); the TUI reports it and
  the operator can run that one standalone with `PORT`.
- **Session key**: `sha256(ClientSession::namespace())` — the fork's normalised namespace
  (`Mcp-Session-Id` header, else hashed `_meta.openai/session`), never an independent parse.
  Requests with no namespace use the fixed key `anonymous`.
- **Binding**: `{sessionKey → {bindingId (UUID), instanceId, workspace, lastUsedMs}}`.
- **Worker-side namespace = binding**: the router replaces `Mcp-Session-Id` on forwarded requests
  with `b-<bindingId>` (anonymous bindings forward no header, as today). Every new binding —
  including a return to a worker the session used before — therefore starts with empty worker
  state: no instruction, no active project, no jobs or results. When a binding ends the router
  sends the old instance a best-effort `DELETE` for `b-<bindingId>`, which cancels that
  binding's jobs and drops its results through today's `delete_mcp`.

## Registry (private operational state)

`~/.catdesk/workspace_router.toml`, mode 0600 in the 0700 `~/.catdesk`. It may hold canonical
workspace paths, ports, pids, instance ids and hashed session keys. It never holds raw session
ids, tokens, slugs or tool data.

- **Locking**: every read-modify-write runs under an OS advisory lock on
  `workspace_router.lock` (std `File::try_lock`, as `diagnostics.rs`; 10 ms retry, 1 s cap →
  503 -32043 `WorkspaceRouterBusy`). Routing decisions are single transactions under this lock.
- **Writes**: temp file + fsync + rename + directory fsync (same as `AppConfig::save_to_path`).
- **Recovery**: a registry that fails to parse is renamed to `workspace_router.toml.corrupt-<ts>`
  and replaced by an empty one; every session re-resolves and `router_registry_reset` is logged.
- **Bounds** (2026-09-19 forbids unbounded maps): bindings ≤ 1024, evicting least-recently-used
  bindings with no in-flight request; binding TTL 1 h since last use (`lastUsedMs` written at most
  once per minute per binding); pending selections ≤ 32; waiters per router ≤ 64; port
  reservations ≤ 99 (the range), pruned with the 30 s client TTL. Hitting a cap → 503 -32043.

## Liveness

`Live` = pid alive and identity matches `{name, pid, instanceId, workspaceCanonical, router=false}`.
`Uncertain` = pid alive but the probe fails on transport (upstream c31e14bf) — **kept**, never
rebound: calls get 502 -32041 `WorkspaceWorkerUnavailable`. `Stale` = pid dead or identity
mismatch → the instance and its bindings are removed.

## Routing a `tools/call` (one transaction under the registry lock)

1. Valid binding to a `Live` instance → forward. `Uncertain` → 502, binding kept.
2. No binding, or binding to a `Stale` instance:
   - a `Live` instance of the **same canonical workspace** exists (the worker was restarted) →
     new binding to it;
   - else, session never bound before and exactly one `Live` instance → new binding to it;
   - else (several instances, or the session used to live in a workspace that is gone) → pending
     selection; no implicit switch to a different workspace;
   - no `Live` instance → 409 -32040 `WorkspaceRoutingError`.
3. **Pending selection**: at most one entry per session key, with a `generation` and a deadline
   of enqueue + 60 s shared by every request of that session waiting on it. FIFO order is for
   display only — every entry has its own deadline. A TUI choice commits with
   compare-and-set on `(sessionKey, generation, instanceId Live)`; a stale generation, a vanished
   entry or a non-Live instance rejects the choice and the TUI re-reads. **Esc** hides the entry
   in that TUI only. **Timeout** removes the entry and fails all its waiters with
   `WorkspaceSelectionTimeout` (-32040). A waiter whose client disconnects is dropped; the entry
   stays until its deadline so a retry joins it.
4. Anonymous follows the same rules with key `anonymous` (one shared binding, as the worker's
   anonymous state is already shared).

## Other requests at the router

- Every POST first passes the fork's `validate_modern_request` (same errors as standalone).
- `ping`, `server/discover`, `resources/list`, `resources/read` (widget template, today's
  `mcp/resources.rs` rules with the router's origin) are answered by the router and never wait on
  the registry lock beyond its 1 s cap, on selection or on DevTools discovery.
- `tools/list` returns a fixed union catalog (`Mode::Both`, multi-tools, handoff) plus browser
  tools discovered once from `chrome-devtools-mcp` in a background task (cached on success; 503
  `DevToolsDiscoveryUnavailable` while it fails; injectable in tests). A worker that does not
  enable a tool answers with its normal error (upstream 686d64ed/297ebdfc).
- `DELETE /mcp`: key from `ClientSession::from_headers` exactly as standalone `delete_mcp`.
  Bound → forward the DELETE (rewritten header) to the instance, then remove the binding; an
  unavailable instance still loses the binding. Pending → remove the entry, waiters fail with
  `WorkspaceSessionEnded`. No namespace → nothing routed, same response as standalone. Requests
  of that session already forwarded finish on the worker; the worker's own DELETE handling
  cancels their jobs as today.

## Time budget

End-to-end for a routed `tools/call` = selection wait (≤ 60 s, only for an unbound session) +
the worker's class deadline (`request_deadline`: 45/60/120 s) + 5 s router margin. The router
does not impose a shorter deadline, so the worker's own 504 with `deadline_stage` reaches the
client. Long work keeps using `start_command`/`poll_command`; edge proxies (Cloudflare ~100 s)
cut the same requests they cut today. Waiting is async (tokio), bounded by the waiter cap, so
waiting sessions never block control requests or other sessions' forwarding.

## Widget actions

Today's action routes (relative to the secret prefix): `POST|OPTIONS binagotchy/archive/save`,
`POST|DELETE|OPTIONS binagotchy/partner`, `POST|OPTIONS agents/path-mode`,
`GET|OPTIONS agents/path-state`, `POST|OPTIONS layout/token-stats`,
`POST|OPTIONS layout/show-detail` (`server.rs` router, `attach_catdesk_instruction_actions`).

- In a forwarded `catdesk_instruction` result the router rewrites each action URL and
  `binagotchyApiBaseUrl` to `{public}{prefix}/w/{bindingId}/{action}?cap=<token>`.
- `cap` = HMAC-SHA256 over `{sessionKey, bindingId, instanceId, action, expiresAt}` (24 h)
  with a random per-router-process key; the closed action list above is the only accepted
  `action` set, each with only its listed methods.
- Forwarding requires a valid, unexpired token **and** the binding still current with the same
  `instanceId`; a rebinding or router restart invalidates every earlier token. `OPTIONS` is
  answered by the router with the same CORS headers the worker sends today, without a token.
- Tokens and query strings are never logged.

## Shared files and cross-process writes

| File | Writers | Guard |
|---|---|---|
| `workspace_router.toml` | router, workers | registry lock, atomic write |
| `router_start.toml` (lock only) | router, workers | start lock |
| `config.toml` | workers (router reads) | new **`config.lock`** OS lock around every write |
| `logs/connections.jsonl` | router only in shared mode | existing diagnostics lock |
| `logs/workers/<instanceId>/connections.jsonl` | that worker | existing diagnostics lock |
| `logs/router.log` | router, workers | append under `router.log.lock` |

`config.toml` today is a whole-snapshot write guarded only in-process (`APP_CONFIG_IO_LOCK`).
In shared mode several workers write it, so (phase 3):
- every write becomes load-under-lock → apply → atomic save;
- `persist_state` applies only the settings this process **changed** since its last save
  (dirty tracking), so one worker cannot revert another's change;
- usage counters persist as **deltas** since the last successful save, so totals from several
  workers add up instead of overwriting;
- slug and tunnel provider changes are refused while another worker is registered (router start
  lock held while checking), because the router and the connector URL depend on them.

## Diagnostics

- Router writes `connections.jsonl` (it sees every public request) plus allowlisted events
  `session_routed`, `session_selection_pending`, `session_selection_timeout`,
  `worker_unavailable`, `router_registry_reset`, carrying a short hash of `instanceId` and the
  port — never paths, session keys, tokens or arguments.
- Workers write `logs/workers/<instanceId>/connections.jsonl` (unique per instance, so no lock
  collision; directories older than 7 days are pruned at worker start).
- `router.log`: lifecycle (start/restart/exit/panic), 1 MiB with one rotation, credential
  redaction (upstream e3e45d53).
- `docs/connection-diagnostics.md` documents all of it.

## TUI (worker)

- Selection modal for the front visible pending entry whose candidates include this instance:
  candidates (workspace, mode, access, state), Enter commits, Esc hides.
- Router panel: router state, instances with `Live`/`Uncertain` and bound-session counts.
  The full upstream dashboard is catdesk-7cb.3.

## Not ported

| Upstream | Why |
|---|---|
| router-side instruction gate (4bc78953) | the per-binding worker namespace gives the same guarantee |
| launch mode/access not saved (4bc78953) | product change independent of routing — separate decision |
| `--headless` workers | no use case in the fork yet |
| `router-diagnostic.log` (8b3ad6b2) | covered by `connections.jsonl` events |
| Windows `OpenProcess` fix (5f3395a1) | fork runs on Linux/WSL |
| capability-aware binding (e0520669, f1b370f5) | removed upstream (686d64ed) |

## Delivery (one reviewed commit per phase)

1. **Registry + locks**: `src/router/registry.rs` — transactions over a path, atomic save,
   corrupt recovery, bounds, liveness classification, resolution rules, pending CAS.
2. **Router server**: `catdesk --router`, forwarding with header rewrite and instance check,
   local control methods, catalog, DELETE, waiters, router diagnostics; tests against in-process
   fake workers.
3. **Worker integration + shared config**: `sharedRouter`, spawn/heartbeat/restart, instance
   identity, `config.lock`, dirty-field persist, usage deltas, worker diagnostics dir, README.
4. **TUI**: selection modal, router panel, slug/provider guard.
5. **Widget action proxy**.

## Acceptance (each item has an automated test unless marked manual)

- Standalone (`sharedRouter = false` / `PORT`): full suite unchanged, no router file touched.
- Modern MCP parity: the same invalid requests get the same status, error code and headers through
  the router as standalone.
- Binding: a session's calls all reach one instance; concurrent first calls of one session create
  one binding / one pending entry; two TUIs choosing at once → exactly one commit wins.
- Rebinding to a previously used worker starts with no instruction, project, jobs or results.
- Instance safety: a reused port with a new instance gets no traffic for old bindings (409).
- Topology: worker restart on the same root rebinds automatically; worker death with a different
  root remaining → pending selection, never an implicit switch; `Uncertain` never rebinds.
- Same canonical root (incl. via symlink) cannot register twice.
- Bounds: caps return 503 `WorkspaceRouterBusy`; TTL expiry never hits an in-flight binding.
- Selection timeout fails every waiter of that session within 60 s of enqueue.
- DELETE for bound / pending / anonymous / unavailable-worker sessions as specified.
- Control requests stay responsive (< 1 s) while 64 waiters wait and DevTools discovery hangs.
- Widget: every listed action and method works through the proxy; wrong action/method, expired,
  rebound, or cross-session tokens are rejected; OPTIONS works without a token.
- Shared config: two workers changing different settings and accumulating usage concurrently lose
  neither setting nor usage.
- Diagnostics: router and workers write without lock collisions; no raw session id, path, token or
  argument appears in `connections.jsonl`, worker logs or `router.log`.
- Router restart: the next heartbeat restarts it; existing bindings persist; widget tokens from
  before the restart are rejected (manual + test).

## Status: DRAFT — not approved (Sol REWORK cf760d57, then 044ebe1a)

Open issues from the second review, to settle before any implementation:
1. Keep a bounded **assignment history** separate from live bindings — after a Stale instance,
   eviction, TTL or registry reset the router cannot tell "never bound" from "workspace gone".
2. **Anonymous** bindings still share the worker's anonymous state — needs its own per-binding
   internal identity to get the promised reset; anonymous DELETE must keep today's side effects
   (results evicted, gate reset, connection state).
3. Full **binding lifecycle** (accept → in-flight → closing → cleanup) so DELETE, eviction and
   widget actions synchronise with requests already forwarded.
4. Heartbeat fields (`lastSeenMs`) in the registry and the exact registration/expiry/router
   start-stop protocol, with partial-failure tests.
5. No network probe while holding the registry lock: probe outside, re-validate inside.
6. `binagotchyApiBaseUrl` is a base URL for several actions — per-action tokens need a widget
   payload/client change.
7. Explicit trust model between the public router and worker endpoints (internal auth, not just
   `instanceId`), with negative tests.
8. Every `config.toml` writer (standalone `PORT` processes too) must use the same lock+merge;
   slug/provider change lifecycle with a live router.
9. Full HTTP/MCP parity matrix (GET 405, notifications, malformed JSON, body limits, headers).
10. First-call budget: selection wait + worker deadline can exceed the tunnel limit — define the
    first-call/retry contract.
11. Inventory of every persistent writer under `~/.catdesk` (job store, result store, handoffs,
    widget data…) with ownership, locking, namespace and cleanup across workers.
