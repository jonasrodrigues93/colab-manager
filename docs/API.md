# HTTP API

The daemon serves a JSON API under `/api/v1` on `http://127.0.0.1:3840` (the
same endpoints the Web UI and the `cm` CLI use, so they never disagree). The
Web UI itself lives on `/` (Dashboard), `/templates`, `/secrets`, `/history`
and `/settings`.

Conventions:

- Errors are non-2xx with a short plain-text/JSON body. `402` means blocked by
  spending limits; `409` means a conflicting operation (e.g. pod already has an
  active session); `400`/`404` are usage/not-found.
- `cm <cmd> --json` wraps these endpoints and normalizes exit codes: `0` ok,
  `2` bad usage/not found, `3` budget blocked, `4` wait timeout, `5` runtime.
- Log streams are Server-Sent Events (`data:` lines).

## Daemon & status

| Method & path | Description |
|---|---|
| `GET /api/v1/health` | Liveness probe (`{"ok":true}`). |
| `GET /api/v1/status` | Full `StatusSnapshot`: balance, rates, eligible GPUs, GPU measurements, limits, watchdog status, pods (with template, active session, usage, leases, recent logs) or templates, missing secrets, usage errors. |
| `GET /api/v1/history` | `HistorySnapshot`: spend samples, per-template totals, events ("what happened"). |
| `POST /api/v1/usage/refresh` | Force a fresh `colab usage` sample; returns the snapshot. |

## Templates

| Method & path | Description |
|---|---|
| `GET /api/v1/templates` | List templates. |
| `GET /api/v1/templates/{id}` | One template. |
| `POST /api/v1/templates` | Create (body: full `Template` JSON). |
| `PUT /api/v1/templates/{id}` | Replace (body: full `Template` JSON). |
| `DELETE /api/v1/templates/{id}` | Delete template (does not delete pods' saved files). |
| `GET /api/v1/templates/{id}/scripts/{install\|start}` | Read a script (`{"kind", "content"}`). |
| `PUT /api/v1/templates/{id}/scripts/{install\|start}` | Write a script (`{"content"}`). |

## Pods

| Method & path | Description |
|---|---|
| `GET /api/v1/pods` | List pods (`PodView[]`). |
| `GET /api/v1/pods/{id}` | One pod. |
| `POST /api/v1/pods` | Deploy. Body: `{"template_id", "name"?, "gpu"?, "start"?, "initiator"?, "lease_owner"?, "lease_ttl_secs"?, "no_restore"?}`. `start:false` creates a stopped pod. Returns `{pod, session?}`. |
| `POST /api/v1/pods/{id}/start` | Start (body like `StartRequest`: `initiator`, `gpu`, `lease_owner`, `lease_ttl_secs`, `no_restore`). |
| `POST /api/v1/pods/{id}/stop` | Stop (`{"reason"?}`); backs up user folders first. |
| `DELETE /api/v1/pods/{id}` | Delete a stopped pod and its saved backups. |

## Sessions (template-level entry points)

`/api/v1/sessions/{id}/…` accepts a pod id or a template id (a template id
starts its default pod, creating it if needed).

| Method & path | Description |
|---|---|
| `POST /api/v1/sessions/{id}/up` | Start; body `StartRequest`. |
| `POST /api/v1/sessions/{id}/down` | Stop; body `{"reason"?}`. |
| `POST /api/v1/sessions/{id}/backup` | Back up user folders now. |
| `POST /api/v1/sessions/{id}/pull` | Download an artifact: `{"remote_path", "local_path"}`. |
| `POST /api/v1/sessions/{id}/extend` | Keep alive longer: `{"minutes"}`. |
| `GET /api/v1/sessions/{id}/logs?tail=N` | Recent log lines. |
| `GET /api/v1/sessions/{id}/logs/stream` | SSE stream of live log lines. |

## Leases

A lease marks "this owner is using the VM"; while any lease is active the VM
will not idle-shutdown.

| Method & path | Description |
|---|---|
| `POST /api/v1/leases` | Acquire: `{"template_id", "owner", "ttl_secs"}`. |
| `POST /api/v1/leases/{id}/renew` | Renew: `{"ttl_secs"}`. |
| `DELETE /api/v1/leases/{id}` | Release. |

## Secrets

Values are stored in the OS keyring (service `colab-manager`), or in the
database when the daemon runs with `CM_SECRETS_BACKEND=sqlite`; never in YAML
or logs. `PUT` also records which templates may use the secret.

| Method & path | Description |
|---|---|
| `GET /api/v1/secrets` | `SecretInfo[]`: name + templates using it (never values). |
| `PUT /api/v1/secrets/{name}` | Set: `{"value", "templates"?}`. |
| `DELETE /api/v1/secrets/{name}` | Delete. |

## Limits

| Method & path | Description |
|---|---|
| `GET /api/v1/limits` | `SpendingLimits`: `min_balance_cu`, `daily_limit_cu`, `monthly_limit_cu` (nullable), `month_start_day`. |
| `PUT /api/v1/limits` | Replace limits (body: `SpendingLimits`). |

## Auth

| Method & path | Description |
|---|---|
| `GET /auth/login` | Browser flow. On a loopback host it redirects to Google and the callback returns to `/auth/callback`; on any other host (daemon on a server) it serves a page to paste the code Google shows. |
| `GET /auth/callback` | OAuth callback (used by the Web UI). |
| `POST /api/v1/auth/start` | Headless flow: returns `{auth_url, state, code_verifier, redirect_uri}`. |
| `POST /api/v1/auth/complete` | Exchange a pasted code: `{"code"}`. |
| `POST /api/v1/auth/import` | Import an ADC/authorized-user JSON key: `{"json"}`. |
| `POST /api/v1/auth/logout` | Remove the managed ADC file and clear token caches. |