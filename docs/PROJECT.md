# colab-manager

Local manager for Google Colab VMs created with the official Colab CLI
(`google-colab-cli`). Goal: use the monthly Colab compute units (CU) without
wasting them on idle VMs.

## Context

- Colab plan: 200 CU/month. Colab VMs are ephemeral: no persistent disk, no
  snapshots, no custom images. A stopped VM costs nothing.
- Personal Colab has no configurable idle shutdown (only Colab Enterprise has).
  An idle GPU VM keeps burning CU until `colab stop`.
- Persistence options: Google Drive (`colab drivemount`) and Hugging Face for models.

## Validated in the POC (`~/Projects/colab-manager-poc`)

- **VM fallback (dead-man switch):** a watchdog process on the VM releases the
  VM if the local manager sends no keepalive for 5 min. Validated: release
  happened 5m18s after the last keepalive.
- **How the VM releases itself:** Colab's `/tun/m/unassign/{endpoint}` endpoint
  (GET for an XSRF token, then POST), the same call `colab stop` makes.
  `google.colab.runtime.unassign()` does not work with CLI sessions.
- **Token sent to the VM:** a short-lived access token (≤1 h) with only the
  `colaboratory` + `userinfo.email` scopes. `colaboratory` alone gets a 401. No
  refresh token, Drive or Cloud access ever reaches the VM.
- **Keepalive transport:** `colab upload` of a heartbeat JSON file (~1–3 s each).
- **Paths:** `colab upload` paths are relative to `/` (use `content/...`).
- **Watchdog process:** started from the kernel with `start_new_session`; it
  runs on its own, with nothing connected.
- **CU cost:** a CPU VM costs ~0.08 CU/h.

## Features

### CLI to start/stop a template

The most important resource of the manager. Whit a cli interface models can start and use a template to execute tasks. 

Each template has a contract communication. The contract is the real endpoints of service. For example: confyUI, llama.cpp. The manager start a VM and return or bridge the communication (need analyze) 

**Proposed details**

- Every command accepts `--json` and returns stable exit codes.
- Session states: `creating → setup → ready → idle → stopping → stopped`, plus `failed`.
- `cm template show X --json` returns the template's contract (see *Communication*).
- `cm wait-ready X --timeout N` blocks until the health check passes, so agents
  do not have to poll.

### UI/UX with dashboards, history use credit and consumption/hour by running VM

All template should save your costs and it will show as costs/hour. The user can see used credit history, actual balance and use by hour (for running VM) with prevision of how many hours have with actual consumption.

**Proposed details**

- `colab usage` only gives the balance and the current rate. The daemon samples
  it every N minutes and stores the samples to build the history.
- Cost per template = measured rate × running time, saved per session.
- Forecast = balance ÷ current rate (hours left at this pace).
- The UI is a local web dashboard served by the daemon. It uses the same API as
  the CLI, so they never disagree.

### UI Templates

User can see the templates setup, with history use and configurations. User can change the VM setup in interface without need edit any file.

User can start/stop each time a new VM. 

### Agent first management

Agents is the principal user for: create templates, start/stop templates. The specs/docs should clear for agents.

When a VM is starting (setup, downloading, not ready) the agents receive this information. We save statistics of setup time and return to agent, then he can test if VM is done.

**Proposed details**

- Setup is recorded per phase, with its duration: VM allocation, setup script,
  model download, health check.
- Status returns the current phase and the estimated time left, based on the
  template's history.
- An agent skill/doc file ships with the project, like the Colab CLI's own.

## Communication (agents, opencode, UI)

The manager exposes each running template on a fixed local port. Clients never
talk to Colab directly.

```
opencode / agent / browser
      │  http://localhost:18080/v1   (llama.cpp, OpenAI API)
      │  http://localhost:18188      (ComfyUI UI + API + websocket)
      ▼
colab-manager (local bridge)  ──tunnel──►  Colab VM :8080 / :8188
```

- **Contract per template:** service name, VM port, local port, health check
  (`/health` for llama.cpp, `/system_stats` for ComfyUI) and protocol
  (`openai`, `comfyui`).
- **Activity signal:** the bridge sees every request, so "no request in N
  minutes" is the main idle rule. It is simpler and more reliable than GPU usage.
- **llama-swap integration:** a Colab template can be a llama-swap entry whose
  `cmd` runs `cm up` and points at the local port. opencode asks for a model
  such as `colab/qwen-72b`; the VM starts on the first request and stops when
  idle (scale to zero).

**Tunnel options (to validate in a POC):**

1. SSH port forwarding through `colab ssh --proxy-mode`. Standard, supports
   websockets. Unknown: whether Colab's SSH allows `-L`.
2. Colab's own runtime proxy: `https://<port>-<endpoint>...colab.dev?colab-runtime-proxy-token=...`.
   The token carries `port: 8080`, so other ports may need their own token.
3. cloudflared / ngrok from the VM. Works, but exposes the service to the
   internet and needs auth. Last resort.

## Candidate features (from other cloud services)

| Feature | Inspired by | Why |
|---|---|---|
| Leases: each agent holds a lease; the VM stops only with no leases and no traffic | SkyPilot, k8s | Several agents share one VM safely |
| Budget limits: per session, day, month, plus a minimum balance to start | Vast.ai, RunPod | Protects the monthly CU |
| Estimate before start: CU/h, setup time, hours left | RunPod | The agent decides with numbers |
| Supported GPU list per template, e.g. `hardware: [l4, t4]`; one is chosen at start, GPUs the account can't get are greyed out, no automatic fallback | — | Predictable cost and hardware |
| Hooks: `on_ready`, `pre_stop` (sync outputs to Drive); periodic sync | RunPod, Modal | The disk is wiped, also on watchdog shutdown |
| Environment cache: `.tar` on Drive, rebuilt when setup changes | Modal image cache | Faster setup |
| Secrets in the keyring, injected only into the VM | RunPod secrets | HF tokens etc. |
| Recovery: recreate the VM if Colab kills it mid-task (optional) | SkyPilot managed jobs | Colab has a max session length |
| `cm logs X -f` | all | Debugging setup |

## Design

`docs/design.html` is a clickable prototype of the UI (sample data). Concept:
the house at dusk. Each room type is a floor, a running VM is a lit window.

### Vocabulary (interface → technical)

| In the interface | Meaning | Behind the scenes |
|---|---|---|
| Room | A machine rented right now | Colab VM (session) |
| Room type | Recipe for a room: size, tools, rules | Template |
| Open a room | Start a machine from a room type | `cm up <template>` |
| Close the room | Stop the machine; it stops costing credits | `cm down`, Colab unassign |
| Credits | What renting costs; 200 a month | Colab compute units (CU) |
| Address | Where you or your tools reach the room | Local bridge port from the contract, e.g. `localhost:18188` |
| Who's inside | People and agents using the room | Leases + recent traffic on the bridge |
| Checks in | Your computer telling the room it is still there | Keepalive heartbeat |
| Night guard | Closes the room if your computer goes quiet | VM watchdog, 5 min timeout |
| Getting ready | The four steps before a room opens | Allocation, setup script, model download, health check |


