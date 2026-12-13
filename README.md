<div align="center">

# colab-manager

**Your Google Colab GPUs, on demand — and never left burning credits.**

Turn Colab into a self-hosted GPU cloud: one-click pods for ComfyUI, vLLM or
llama.cpp, reachable like a local service, shut down automatically when idle.

[![docker](https://github.com/jonasrodrigues93/colab-manager/actions/workflows/docker.yml/badge.svg)](https://github.com/jonasrodrigues93/colab-manager/actions/workflows/docker.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/built%20with-Rust-orange)
![Docker](https://img.shields.io/badge/docker-amd64%20%7C%20arm64-2496ED)

**English** | [Português (Brasil)](README.pt-BR.md)

![Dashboard](docs/screenshots/dashboard.png)

</div>

## Why colab-manager

Colab gives you a monthly budget of compute units and powerful GPUs — but it
was built for notebooks, not services. VMs can't be paused, nothing shuts them
down when you walk away, and every restart begins from a blank disk.
**colab-manager fixes all three.**

| | Plain Colab | With colab-manager |
|---|---|---|
| **Starting a GPU service** | Open a notebook, reinstall everything, copy URLs by hand | `cm pod start comfy` or one click — install, restore and health check run for you |
| **Using it** | Notebook-only, or ad-hoc tunnels | A stable address like `http://localhost:18188`, ready for your browser, apps and agents |
| **Forgetting it on** | Burns credits all night | Idle auto-stop, daily and monthly caps, plus a watchdog inside the VM if your machine goes quiet |
| **Your files** | Gone when the VM dies | User folders backed up on stop and restored on the next start |
| **Automation** | Manual | JSON CLI, HTTP API and a bundled agent skill |

## What you get

- 🚀 **Pods in one click.** Reusable templates (hardware + `install.sh` +
  `start.sh`) become named pods you start, stop and redeploy at will — pick the
  GPU (T4, L4, A100, H100, TPU…) each time you start.
- 🔌 **Local-feeling services.** Every pod is bridged to a fixed port over SSH,
  so ComfyUI or an OpenAI-compatible endpoint works like it runs on
  your own machine.
- 💸 **Spend you can trust.** Live balance and burn rate, per-template history
  and forecasts, minimum-balance reserve, daily and monthly caps — checked
  before every start and while pods run.
- 🛟 **A safety net that never sleeps.** A dead-man switch runs *inside* the VM:
  if heartbeats stop for 5 minutes (laptop asleep, network down), it saves your
  files and releases the GPU on its own.
- 🤖 **Built for agents.** `cm` speaks JSON with stable exit codes, leases keep a
  VM alive while an agent works, and `cm attach` plugs straight into
  [llama-swap](https://github.com/mostlygeek/llama-swap) for scale-to-zero LLMs.
- 🏠 **Runs where you want.** On your workstation, or in Docker on a home
  server / NAS, with the dashboard and pods available to your whole network.
- 🔐 **Private by design.** Everything stays on your machine: SQLite state,
  credentials in a `0600` file, secrets in your OS keyring (or the local
  database in Docker), redacted from every log.

## Made for

- 🎨 **Image studios.** A ComfyUI pod on an A100 when you have ideas, zero cost
  when you don't. Your workflows and outputs come back on every start.
- 🧠 **Private LLM endpoints.** vLLM or llama.cpp behind an OpenAI-compatible
  URL for your apps, IDE and agents.
- 📉 **Scale-to-zero models.** With [llama-swap](https://github.com/mostlygeek/llama-swap),
  the first request boots the GPU and the VM goes away when the model unloads.
- 🧪 **GPU sandboxes for agents.** Agents start, use and stop their own GPUs
  through the CLI — inside the spending limits you set.

## How it works

1. **Pick a template.** Ready-made examples ship in
   [examples/templates](examples/templates); writing your own is a YAML file and
   two shell scripts.
2. **Start a pod.** colab-manager allocates the Colab VM, installs, restores
   your files, health-checks the service and opens a tunnel — progress live in
   the dashboard.
3. **Use it, then walk away.** The service answers on a fixed port. Idle
   timeouts, spending caps and the in-VM watchdog turn it off for you.

## Get started in a minute

```bash
docker run -d --name colab-manager --restart unless-stopped \
  -p 3840:3840 -p 18000-18019:18000-18019 \
  -v colab-manager-data:/data \
  ghcr.io/jonasrodrigues93/colab-manager:latest
```

Open `http://<your-server>:3840`, sign in with Google, deploy a template.
Native install, CLI tour and NAS setup: **[the guide](docs/GUIDE.md)**.

## Documentation

| | |
|---|---|
| 📘 [Guide](docs/GUIDE.md) | Install (Docker or source), quickstart, CLI, headless servers, security |
| 🧩 [Templates](docs/TEMPLATES.md) | Write your own pods |
| 🤖 [Agent skill](docs/SKILL.md) | How coding agents operate colab-manager (`cm skill`) |
| 🔗 [HTTP API](docs/API.md) | `/api/v1` for integrations |
| 🏗️ [Architecture](docs/PROJECT.md) | How it works inside |

---

colab-manager is an independent open-source project, not affiliated with or
endorsed by Google. It runs on your own Colab account through the official
`google-colab-cli`, within your plan's compute units.

Released under the [MIT License](LICENSE).
