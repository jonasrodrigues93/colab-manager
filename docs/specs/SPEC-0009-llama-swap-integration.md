# SPEC-0009 — llama-swap integration (`cm attach`)

- **Status:** Draft
- **Phase:** 9
- **Depends:** SPEC-0001

## Problem

`docs/PROJECT.md` plans "scale to zero" through llama-swap: a client asks for a
model such as `colab/qwen-72b`, the Colab VM starts on the first request, and
stops when idle. llama-swap starts a model by running a foreground `cmd` and
stops it by terminating that process. `cm up` returns immediately (or after
`--wait`) and does not stay in the foreground, so it does not fit that model.

## Goals

- A foreground command whose lifetime holds a template session open.
- Terminating the command releases the session (and optionally stops the VM).
- A documented llama-swap config example.

## Non-goals

- Changes to llama-swap.
- Translating model names between llama-swap and the VM service.

## Design

### Lease renewal

Add `POST /api/v1/leases/{id}/renew` with body `{"ttl_secs": n}` → updated
lease, or 404 if the lease does not exist or expired. Add
`Db::renew_lease(id, expires_at)` and `ManagerState::renew_lease`.

### `cm attach <template> [--down-on-exit] [--ttl <secs>]`

`--ttl` default 120.

1. Ensure the daemon runs (same as other commands).
2. If the template has no active session, start it (as `cm up`), with
   initiator `attach`. If it is already active, reuse it.
3. Wait until `ready` (same logic as `--wait`, no timeout; it ends only by
   signal or by the session ending).
4. Acquire a lease with owner `attach:<pid>` and TTL `--ttl`.
5. Print one line to stdout: the endpoint URL (e.g. `http://127.0.0.1:18080`).
6. Loop every `ttl / 3` seconds: renew the lease. Also read the session
   state; if it is no longer active (`stopped`, `failed`, `lost`), exit with
   code 1 and print the reason to stderr.
7. On `SIGTERM` or `SIGINT`: release the lease. If `--down-on-exit` and no
   other lease is held on the session, call `cm down` with reason
   `"attach ended"`. Exit 0.

Failure to start (budget, missing secret, setup failure) exits with the same
exit codes as `cm up`.

### Why both lease and idle shutdown

While attached, the lease prevents idle shutdown even if no traffic passes
through the bridge. When llama-swap unloads the model (its `ttl`), it kills
`cm attach`, which releases the lease; the VM then stops through
`--down-on-exit`, or through the template's normal idle rule without it.

### llama-swap example (`docs/SKILL.md`, section "llama-swap")

```yaml
healthCheckTimeout: 900        # Colab start takes minutes; default is too short

models:
  "colab/qwen-72b":
    cmd: cm attach chat-brain --down-on-exit
    proxy: http://127.0.0.1:18080
    checkEndpoint: /health
    ttl: 900                    # unload (and stop the VM) after 15 min unused
```

The implementer must check these keys against the llama-swap version in use and
correct the example if needed.

## Acceptance

1. `cm attach workbench` prints nothing until ready, then the endpoint, and
   keeps running.
2. While attached and with no traffic past `idle_minutes`, the VM stays up.
3. `kill -TERM <pid>` with `--down-on-exit` stops the VM; without it, the VM
   stops at the next idle check after `idle_minutes` of no traffic.
4. Two `cm attach` on the same template share one VM; terminating one with
   `--down-on-exit` does not stop the VM while the other holds its lease.
5. Stopping the VM with `cm down` makes `cm attach` exit with code 1.

## Test plan

- Unit test for `Db::renew_lease`.
- Integration test: attach via a spawned `cm` process against the test
  daemon with the mock client; send SIGTERM; assert lease release and stop.

## Risks

- llama-swap kills the process group; the signal handler must finish lease
  release within a few seconds. Use a 5 s timeout on the HTTP calls in the
  shutdown path.
