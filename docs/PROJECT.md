# Architecture & how it works

`colab-manager` is a local manager for Google Colab VMs created with the official
Colab CLI (`google-colab-cli`). Goal: use the monthly Colab compute units (CU)
without wasting them on idle VMs, and expose every running service to you and to
your agents on a fixed local port.

Everything runs on your machine. The only remote party is Google Colab, reached
through the official CLI. The Web UI, the JSON API and the CLI never talk to
Colab directly — they talk to the local daemon, which is the single owner of
your Colab sessions.

## Components

| Crate | Binary | Role |
|---|---|---|
| `cm-core` | — | Domain models, SQLite database, YAML template loading, budget math, keyring secrets, credential redaction, path resolution. |
| `cm-colab` | — | Adapter around `google-colab-cli`: session create/stop, `exec`, upload/download, usage parsing, Google OAuth login, watchdog bootstrap, and the embedded `vm_watchdog.py`. Also defines the `ColabClient` trait and a deterministic in-memory mock used by tests. |
| `cm-bridge` | — | The SSH tunnel (`ssh -L` with `ProxyCommand=colab ssh --proxy-mode`) and the local TCP bridge that forwards `127.0.0.1:<local_port>` to the tunnel and reports every connection as "activity". |
| `cm-web` | `colab-managerd` | The local daemon: Topcoat server-rendered Web UI, `/api/v1/*` JSON+SSE API, background loops (supervisor, keepalives, usage sampling, VM probes, periodic backups), session lifecycle. |
| `cm-cli` | `cm` | Agent-first CLI. Talks to the daemon over HTTP; auto-starts the daemon when needed; `--json` on every command; stable exit codes. |

`colab-managerd` listens on `http://127.0.0.1:3840` by default
(`CM_HOST`/`CM_PORT` or `HOST`/`PORT`, or `--host`/`--port` override). The CLI
finds it via `CM_DAEMON_URL` / `--daemon-url`.

Pod bridges listen on the daemon's address (`CM_BRIDGE_HOST` overrides it).
With `CM_PORT_RANGE=START-END`, every pod's local port is taken from that
range: the template's `local_port` when it is inside and free, otherwise the
first free port; a pod holding a port outside the range gets a new one on its
next start. Without it, the template's port is used, bumped to the next free one.

### Container image

The `Dockerfile` builds both binaries on `rust:*-slim` and runs them on
`python:*-slim` with `openssh-client`, `tini` and `google-colab-cli` in
`/opt/colab`. Web assets are bundled at build time
(`colab-managerd --bundle-assets`) because the bundler reads crate sources that
only exist in the build stage. The image runs as user `cm` (uid 1000) with
`HOME=/data`, so config and data dirs both land in the `/data` volume; it sets
`CM_HOST=0.0.0.0` and `CM_PORT_RANGE=18000-18019`. The
`.github/workflows/docker.yml` workflow runs the tests and publishes a
multi-arch image (amd64, arm64) to `ghcr.io` on pushes to the default branch and
on `v*` tags.

### Sign-in from another machine

Google's installed-app OAuth client only redirects to loopback. `/auth/login`
therefore checks the request `Host`: on `localhost`/`127.*`/`[::1]` it redirects
to Google with `http://<host>/auth/callback`; on any other host (a server on the
LAN) it serves a page with the Google link and a field for the code Google
shows, posted to `/api/v1/auth/complete` (the same flow as `cm login`).

## Storage layout

| Path | Contents |
|---|---|
| `~/.config/colab-manager/` | Config dir (`CM_CONFIG_DIR`): `templates/<id>/` and the managed Google ADC file `colab-adc.json` (mode `0600`). |
| `~/.local/share/colab-manager/` | Data dir (`CM_DATA_DIR`): `state.db` (SQLite), `logs/`, `userdata/<pod>/` backups, `ssh/<session>/` per-session key pairs, `colab-managerd.pid`, `colab-managerd.log`. |
| `~/.config/colab-cli/sessions.json` | Session list written by `google-colab-cli` (`COLAB_CLI_SESSIONS_FILE` overrides). The daemon reads it for endpoints and runtime proxy info. |
| OS keyring, service `colab-manager` | Template secret values (`cm secret set`); in `state.db`, unencrypted, with `CM_SECRETS_BACKEND=sqlite` (the Docker default). |

The SQLite database holds everything the UI and history show: templates are on
disk, but sessions, pods, per-phase setup timings, spend samples, usage samples,
events ("what happened"), leases and spending limits live in the DB.

## The Colab adapter

`cm-colab` shells out to the `colab` binary (found on `PATH`, at
`~/.local/bin/colab`, or via `COLAB_BIN`):

- `colab new -s <session> [--gpu T4|L4|G4|A100|H100] [--high-mem]` — allocate a VM;
- `colab stop -s <session>` — destroy it (the same call the VM's watchdog makes
  internally through Colab's unassign endpoint);
- `colab exec -s <session> --timeout 0` — run Python or `%bash` code on the VM
  (`--timeout 0` disables the *idle* limit; the overall timeout is enforced by
  the daemon and `kill_on_drop` kills a hung child);
- `colab upload` / `colab download` — file transfer, used for scripts, secrets,
  heartbeats and user-folder backups;
- `colab sessions` / `colab usage` — list runtimes and read the CU balance/rate
  (plus `eligibleGpus` from the debug log, which is never surfaced).

Every command has a hard timeout and its stderr is run through
`redact_credentials` before it can reach a log or an error: Colab's CLI can echo
request URLs that contain runtime proxy tokens.

### Authentication

Three modes, in order of preference:

1. **Managed ADC** — `~/.config/colab-manager/colab-adc.json`, written by
   `cm login` (Google OAuth2 with PKCE; the Web UI redirects straight back to
   `/auth/callback`, the CLI uses Google's copy-paste landing page) or imported
   from a JSON key. Mode `0600`; removed by `cm logout`.
2. **Keyring** — whatever `google-colab-cli` itself saved.
3. **gcloud ADC** — `google.auth.default()` outside Compute Engine.

The token sent *to the VM* is a short-lived access token with only the
`colaboratory` + `userinfo.email` scopes; no refresh token, Drive or Cloud
access ever reaches the VM.

## Templates and pods

A **template** is a directory on disk (`docs/TEMPLATES.md`): metadata, hardware
list, `install.sh`, `start.sh`, service contract and limits. A **pod** is a
persistent record (`id`, `template_id`, `preferred_gpu`, `local_port`,
`total_spent_cu`) that owns the VM lifecycle: each pod gets its own Colab
session name (`cm-<pod-id>`), its own local port and its own user-folder
backup. `cm up <template>` starts the pod named after the template, creating it
on first use.

### Session states

`creating → setup → ready → idle → stopping → stopped`, plus `failed` and
`lost`. `ready` and `idle` are the states that keep a VM alive; the daemon
counts bridge traffic and GPU load (≥ 10 % in the periodic probe) as use, and
leases plus `cm extend` as explicit "keep it alive" signals.

### Start pipeline

`start_pod` resolves the GPU (single-GPU templates start automatically;
multi-GPU templates require `--gpu`; a GPU the account is known not to be able
to get fails before anything is created — there is **no fallback**), checks the
spending limits, resolves the template's secrets from the keyring, records the
session and spawns the pipeline:

| Phase | What happens |
|---|---|
| 0 `allocation` | `colab new` with the chosen GPU; the endpoint is read from the CLI's sessions file. |
| — | Watchdog bootstrap (idempotent, 3 retries per step): create `/content/cm`, upload the first heartbeat, verify it, start `vm_watchdog.py`. Then secrets are uploaded to `/content/cm/secrets.env` (mode `0600`). |
| 1 `install` | `install.sh` runs on the fresh VM as root with `/content` writable, bounded by `install_timeout_secs`. |
| 2 `restore` | If a local backup exists for this pod, it is uploaded and extracted over `/`. |
| 3 `health_check` | `start.sh` must launch the service in the background and return within 120 s; then an SSH tunnel + local bridge are opened and `contract.health` is polled (60 × 2 s). |

Each phase's duration is recorded (`typical_phases_secs` in the UI is the
history of these), and the session becomes `ready` with an event in the history.
Finally the VM is probed once for its resource bars.

### Stop pipeline

`stop_pod` (manual `cm down`/`cm pod stop`, idle timeout, budget cap, or the
watchdog's aftermath) marks the session `stopping`, **backs up the user folders
first** (a failed backup never blocks the stop — budget protection wins; the
previous backup is kept), then closes bridge and tunnel, deletes the session's
SSH key, calls `colab stop`, releases the session's leases and records the
spend.

### Session loss

A daemon restart or a Colab preemption can orphan a session. `reconcile_sessions`
compares the DB with `colab sessions`: a runtime that disappeared moves the
session to `lost` (or recreates it when the template sets `on_lost: recreate`).
`cm wait-ready` and `cm attach` surface `lost` explicitly; agents must not
assume in-flight work survived it.

## Connectivity: tunnel + bridge

Colab allows **one SSH connection per runtime**, so the daemon owns it:

1. At start it generates a per-session ed25519 key pair under
   `~/.local/share/colab-manager/ssh/<session>/` (deleted when the session ends).
2. `SshTunnel` spawns `ssh -N -L 127.0.0.1:<random>:127.0.0.1:<vm_port>` whose
   `ProxyCommand` is `colab ssh --proxy-mode --force -i <key.pub> -s <session>`.
   The master connection exposes a control socket so `cm ssh` can multiplex a
   shell over the same slot. On Linux the child gets `PR_SET_PDEATHSIG` so a
   dead daemon never leaves an orphan holding the runtime's SSH slot.
3. `BridgeManager` listens on the pod's `local_port` and TCP-proxies every
   connection to the tunnel, invoking a callback that resets the idle timer —
   this is the main "is anybody using it?" signal.
4. After a daemon restart, `reattach_active_tunnels` reopens the tunnels of
   pods that are still `ready`/`idle` on Colab, retrying while Colab frees the
   previous SSH slot (HTTP 429 for a few seconds).

## The safety net

Three independent mechanisms protect your CU:

- **On-VM dead-man switch.** `vm_watchdog.py` (embedded in the binary) polls
  `/content/cm/heartbeat.json` every 15 s; the daemon re-uploads it every 60 s
  through `colab upload`. If the file is older than 300 s — your machine slept,
  the daemon died, the network dropped — the watchdog releases the VM through
  Colab's own unassign endpoint, the same call `colab stop` makes.
- **Idle shutdown.** No bridge traffic, no GPU load, no lease and no extension
  for `idle_minutes` ⇒ the supervisor stops the pod.
- **Spending limits.** Checked before every start (`min_balance_cu`,
  `daily_limit_cu`, optional `monthly_limit_cu` over a billing window anchored
  at `month_start_day`) and continuously while running (per-session
  `budget_per_session`, daily, monthly). Exceeding a cap stops the pod.

Cost accounting is local: the daemon samples `colab usage` every 180 s and
accrues `rate_cu_h × elapsed` per second into each session and into today/month
totals, so history, forecasts ("hours left at this pace") and the UI stay in
sync without polling Colab on every tick.

## Persistence model

The VM disk is disposable. What survives a stop:

- **User folders** declared in the template (`user_folders`), tarred on the VM,
  downloaded to `userdata/<pod>/latest.tar.gz` (+ `previous.tar.gz`), 200 MiB
  limit, backed up on stop, every 10 min while ready/idle, and manually with
  `cm backup`. These are configs/workflows, not outputs.
- **Pod records** (name, GPU preference, port, saved-file bookkeeping) and
  **history** in SQLite.

Outputs (images, files) belong to the client: fetch them through the service API
on the local port (e.g. ComfyUI `/view`) or `cm pull` before stopping. Anything
not downloaded is lost when the VM dies.

## The Web UI

Server-rendered HTML (Topcoat) with progressive enhancement; no build step for
the frontend beyond bundling `styles.css`/`app.js` beside the executable. Pages:

- **Dashboard** — active/stopped pods, live credits, spending-right-now rate,
  safety net status, per-VM usage bars, 14-day spend chart, month-by-template,
  recent activity.
- **Templates** — the blueprints with GPUs & cost, typical startup, auto-stop
  rules, endpoints; deploy/edit inline.
- **Secrets** — keyring-backed secret management with the redaction/injection
  rules explained on-page.
- **History** — spend per day and per template, forecast, and the event timeline
  ("what happened"), filterable by automatic vs. problems.
- **Settings** — spending limits, billing day, Colab account, sign out.

The UI uses the same `/api/v1` endpoints as the CLI, so they can never disagree.

## CLI contract (agents)

- Every command accepts `--json` and returns stable exit codes: `0` ok, `2`
  invalid arguments or not found, `3` blocked by spending limits, `4`
  `wait-ready` timeout, `5` daemon unreachable or Colab failure.
- `cm wait-ready <id> --timeout N` blocks until the health check passes so
  agents do not poll.
- `cm attach` is the scale-to-zero bridge for supervisors like llama-swap: it
  prints the endpoint URL, renews a lease every `ttl/3`, exits `1` if the session
  stops, and releases the lease (and optionally stops the VM) on SIGTERM/SIGINT.
- `cm skill` prints `docs/SKILL.md`, the operator guide for coding agents, which
  is compiled into the binary.

## Testing

`cm-web/tests/integration.rs` drives the daemon against `MockColabClient`
(deterministic, in-memory): allocation failures, lost sessions, budget blocks,
lease behaviour, backup/restore and pulls are all covered without touching
Google. Unit tests cover the budget math, template loading, secret redaction
and the CLI output parsers.

## UI vocabulary

The interface borrows a house metaphor so humans and agents share words:

| In the interface | Means | Behind the scenes |
|---|---|---|
| Room / room type | A machine rented right now / its recipe | Colab VM (session) / template |
| Open / close a room | Start / stop it | `cm up` / `cm down` (unassign) |
| Credits | What renting costs | Colab compute units (CU) |
| Address | Where you or your tools reach the room | Local bridge port |
| Who's inside | Leases + recent traffic on the bridge | Leases + bridge activity |
| Checks in | Your computer telling the room it is still there | Keepalive heartbeat |
| Night guard | Closes the room if your computer goes quiet | VM watchdog, 5 min timeout |
| Getting ready | The four steps before a room opens | Allocation, install, restore, health check |