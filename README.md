# colab-manager

**English** | [Português (Brasil)](README.pt-BR.md)

Run your Google Colab VMs like a serverless fleet: reusable templates, on-demand
pods, local service bridges and spending guardrails — so your monthly compute
units are never burned on idle GPUs.

`colab-manager` is a **daemon** (on your machine, or in Docker on a server / NAS) plus an **agent-first CLI** (`cm`) and a
**Web UI**. It drives the official [Google Colab CLI](https://github.com/google-colab)
(`google-colab-cli`) to create, configure, expose and destroy Colab VMs, while
keeping them safe to walk away from.

![Dashboard](docs/screenshots/dashboard.png)

## Why this exists

Google Colab hands you a monthly allowance of **compute units (CU)** and a set of
ephemeral VMs:

- **VMs cannot be paused or snapshotted.** Stopping destroys the disk; starting
  rebuilds the environment from scratch.
- **Personal Colab has no idle shutdown.** An idle GPU VM keeps burning CU until
  somebody runs `colab stop` — and at night, or while an agent works elsewhere,
  that somebody never comes.
- **You and your agents want GPUs on demand.** A ComfyUI box for image generation,
  an OpenAI-compatible `llama.cpp` server, a throwaway workbench — up when needed,
  gone when idle, without manual babysitting.

`colab-manager` turns that constraint into a fleet you can trust:

| Idea | What it means here |
|---|---|
| **Template** | A reusable recipe: hardware, `install.sh`, `start.sh`, service contract, limits. |
| **Pod** | A persistent deployment from a template: its own name, GPU preference, local port and saved files. |
| **Local bridge** | Every running service is reachable at `http://127.0.0.1:<port>` through an SSH tunnel to the VM. |
| **Dead-man switch** | A watchdog *inside the VM* releases it if your computer stops sending heartbeats. |
| **Spend guardrails** | Per-session, daily and monthly credit caps; minimum-balance reserve before starting. |
| **Agent-first** | `cm` speaks JSON with stable exit codes; there is an HTTP API and a bundled operator skill (`cm skill`). |

## Screenshots

| | |
|---|---|
| ![Dashboard](docs/screenshots/dashboard.png) | ![Templates](docs/screenshots/templates.png) |
| **Dashboard** — running and stopped pods, setup progress, credits, activity | **Templates** — blueprints, GPUs & cost, deploy |
| ![History](docs/screenshots/history.png) | ![Settings](docs/screenshots/settings.png) |
| **History** — spend per day and per template, forecast | **Settings** — spending limits, allocation timeout, hardware, account |
| ![Secrets](docs/screenshots/secrets.png) | |
| **Secrets** — keyring-stored values injected into the pods that use them | |

## How it works (short version)

```
you · agent · browser · llama-swap
        │   http://127.0.0.1:<local port>
        ▼
colab-managerd (local daemon, 127.0.0.1:3840)
        │   SSH -L tunnel  (ProxyCommand: colab ssh --proxy-mode)
        ▼
Colab VM :<vm port>          ◄── keepalive heartbeat every 60 s
        │                        (on-VM watchdog releases the VM
        ▼                         if heartbeats stop for 5 min)
Google Colab API (via google-colab-cli)
```

Starting a pod runs four recorded phases — **allocation → install → restore →
health check** — then the service is live on a fixed local port. Stopping backs
up the template's user folders and destroys the VM. Everything (sessions, spend,
history, leases) is stored locally in SQLite; secrets live in your OS keyring.

Full details: [docs/PROJECT.md](docs/PROJECT.md) (architecture),
[docs/TEMPLATES.md](docs/TEMPLATES.md) (template authoring),
[docs/API.md](docs/API.md) (HTTP API), [docs/SKILL.md](docs/SKILL.md) (agent guide).

## Install

Two ways to run it: **Docker** for a server or NAS (no desktop needed), or
**from source** on your workstation.

### Docker (server / NAS)

The image `ghcr.io/jonasrodrigues93/colab-manager` (linux/amd64 and
linux/arm64) ships the daemon, `cm`, `ssh` and `google-colab-cli`. Start from
the example [deploy/docker-compose.yml](deploy/docker-compose.yml):

```bash
curl -O https://raw.githubusercontent.com/jonasrodrigues93/colab-manager/master/deploy/docker-compose.yml
docker compose up -d
```

or with plain `docker run`:

```bash
docker run -d --name colab-manager --restart unless-stopped \
  -p 3840:3840 -p 18000-18019:18000-18019 \
  -v colab-manager-data:/data \
  ghcr.io/jonasrodrigues93/colab-manager:latest
```

Then open `http://<server>:3840` and click **Sign in with Google**. Google can
only redirect back to `localhost`, so when the dashboard is reached over the
network the page gives you a link and a box to paste the code Google shows.
`docker exec -it colab-manager cm login` does the same from a terminal.

| Setting | Default in the image | Meaning |
|---|---|---|
| Port `3840` | published | Dashboard and `/api/v1`. |
| `CM_PORT_RANGE` | `18000-18019` | Every pod gets its local port from this range. Publish the same range (`-p 18000-18019:18000-18019`); widen both together for more pods. |
| Volume `/data` | — | Google credential, templates, SQLite state, backups, logs. Keep it across upgrades. |
| `CM_HOST` | `0.0.0.0` | Listen address inside the container; pod bridges follow it. |

A running pod is reachable at `http://<server>:<pod port>`; the dashboard links
use the host you opened it with. Run any CLI command with
`docker exec colab-manager cm <command>`.

Tags: `latest` (default branch), `X.Y.Z` / `X.Y` (releases) and `sha-<commit>`.
To build the image yourself: `docker build -t colab-manager .`.

> Neither the dashboard nor the pod ports have authentication. Publish them
> only on a trusted network, bind them to one interface
> (`-p 192.168.1.10:3840:3840`), or put them behind a reverse proxy / VPN.
> Template secrets need an OS keyring, which the container does not have yet.

### From source (workstation)

Requirements:

- **Linux or macOS** (uses `ssh`/`ssh-keygen`; Linux also gets parent-death cleanup for tunnels).
- **Rust** — the toolchain is pinned by `rust-toolchain.toml` (edition 2024).
- **`google-colab-cli`** (the official Colab CLI) providing a `colab` binary on
  `PATH` or at `~/.local/bin/colab`. Override with `COLAB_BIN`.
- An **OS keyring** (Secret Service) if you want to use template secrets.

```bash
cargo build --release --workspace
# binaries land in target/release/: colab-managerd and cm
```

Optionally put `target/release` on your `PATH`, or install the binaries:

```bash
cargo install --path crates/cm-cli    # installs `cm`
cargo install --path crates/cm-web    # installs `colab-managerd`
```

## Quickstart

```bash
cm daemon start                      # or: cargo run --bin colab-managerd
cm login                             # Google sign-in: open the URL, paste the code

# Web UI: http://127.0.0.1:3840

cm template list
cm pod create my-comfy --template image-studio --gpu l4 --wait
# → ready; ComfyUI is now at http://127.0.0.1:18188 (or the pod's own port)

cm status --json                     # pods, balance, rates, leases, missing secrets
cm pod stop my-comfy                 # backs up user folders, destroys the VM
cm usage --refresh                   # balance, live rate, forecast
```

The CLI auto-starts the daemon when it is not running, and every command accepts
`--json` for machine-readable output.

### Scale-to-zero with llama-swap

`cm attach` turns a template into a supervised foreground process: it starts the
VM, waits for health, renews a lease while you use it, and can stop the VM on
exit when no other lease remains.

```yaml
# llama-swap config.yaml
healthCheckTimeout: 600
models:
  "colab/qwen-72b":
    proxy: "http://127.0.0.1:18080"
    cmd: "cm attach chat-brain --gpu a100 --down-on-exit --ttl 120"
    checkEndpoint: "/health"
    ttl: 900
```

The first request for that model boots a Colab VM; when llama-swap unloads the
model, the VM shuts down. You pay only for what you use.

## CLI at a glance

| Command | What it does |
|---|---|
| `cm login` / `cm logout` | Google sign-in / clear saved credentials |
| `cm daemon start\|stop\|status` | Manage the local daemon |
| `cm template create\|list\|show\|update\|delete\|script` | Author and inspect templates |
| `cm pod create\|start\|stop\|list\|delete` | Deploy and manage persistent pods |
| `cm up` / `cm down` / `cm extend` | Start/stop/keep a session running |
| `cm wait-ready` / `cm status` / `cm logs [-f]` | Block until ready, inspect, stream logs |
| `cm ssh <pod> -- <cmd>` | Shell or command on the running VM |
| `cm pull <pod> <remote> [local]` | Download artifacts before the VM dies |
| `cm backup` / `cm attach` | Manual user-folder backup / supervised foreground use |
| `cm lease list\|acquire\|release` | Leases that keep a VM from idling out |
| `cm secret set\|list\|delete` | OS-keyring secrets injected into VM scripts |
| `cm limits show\|set` | Minimum balance, daily/monthly caps, billing day |
| `cm usage [--refresh]` | Balance, rate, forecast |
| `cm skill` | Print the bundled agent guide |

Exit codes are stable: `0` ok, `2` bad usage/not found, `3` blocked by spending
limits, `4` wait timeout, `5` daemon unreachable or Colab failure.

## Where things live

| Path | Contents |
|---|---|
| `~/.config/colab-manager/templates/<id>/` | `template.yaml`, `install.sh`, `start.sh` |
| `~/.config/colab-manager/colab-adc.json` | Managed Google credentials (mode `0600`) |
| `~/.local/share/colab-manager/state.db` | SQLite: sessions, pods, spend, history, leases, limits |
| `~/.local/share/colab-manager/userdata/<pod>/` | User-folder backups (`latest.tar.gz`, `previous.tar.gz`) |
| `~/.local/share/colab-manager/logs/` | Daemon log (rotated) |
| OS keyring, service `colab-manager` | Template secret values |

In the Docker image all of this lives under the `/data` volume.

Environment overrides: `CM_CONFIG_DIR`, `CM_DATA_DIR`, `CM_HOST`, `CM_PORT`,
`CM_PORT_RANGE` (pod port range, e.g. `18000-18019`), `CM_BRIDGE_HOST` (pod
bridge listen address, defaults to `CM_HOST`), `COLAB_BIN`,
`COLAB_CLI_SESSIONS_FILE`, `CM_DAEMON_URL`.

## Headless server without Docker

The binaries also run directly on a machine without a desktop (needs `ssh`,
`ssh-keygen` and `google-colab-cli` on `PATH`):

1. Start the daemon on the LAN: `colab-managerd --host 0.0.0.0`
   (or `CM_HOST=0.0.0.0`). Pod bridges bind to the same address; set
   `CM_BRIDGE_HOST` to bind them elsewhere and `CM_PORT_RANGE` to pin their ports.
2. Sign in from `http://<server>:3840` (copy-paste code flow) or with
   `cm login` over SSH.
3. Keep it running with systemd, e.g. `/etc/systemd/system/colab-manager.service`:

   ```ini
   [Unit]
   Description=colab-manager daemon
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=youruser
   Environment=CM_HOST=0.0.0.0
   Environment=CM_PORT_RANGE=18000-18019
   Environment=PATH=/home/youruser/.local/bin:/usr/local/bin:/usr/bin:/bin
   ExecStart=/usr/local/bin/colab-managerd
   Restart=on-failure

   [Install]
   WantedBy=multi-user.target
   ```

   then `sudo systemctl enable --now colab-manager`.

## Security model

- From source, the daemon binds to **loopback only** by default
  (`127.0.0.1:3840`); nothing is exposed to your network. The Docker image
  listens on all interfaces inside the container, so what is reachable is
  exactly what you publish with `-p` / `ports:`.
- Google credentials are an *authorized-user* ADC file with mode `0600`, written
  outside the repository; `cm logout` removes it.
- Template secrets never touch YAML, SQLite or logs: they live in the OS keyring
  and are injected into VM scripts as environment variables
  (`/content/cm/secrets.env`, mode `0600`), and are redacted (`***`) from every
  log line and error message.
- Caveat worth knowing: a Colab VM is a **shared Google-hosted machine**. Anything
  running there can read the secrets injected into it for the lifetime of that
  session. Use secrets you can afford to expose to the runtime.

## Development

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

The Colab layer is behind a `ColabClient` trait with a deterministic in-memory
mock, so the daemon and the whole API are integration-tested without touching
Google. Design specs for each feature live in [docs/specs/](docs/specs/).

## License

MIT — see [LICENSE](LICENSE).