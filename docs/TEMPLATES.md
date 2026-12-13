# Templates

A **template** is the recipe for a Colab VM environment: which hardware it runs
on, how it is installed, how its service starts, and which user folders survive
between sessions. A **pod** is a persistent deployment of a template — it owns
the VM session, the local port and the saved files, so you can run the same
template as several independent pods.

## Principles

1. **The VM is disposable.** Colab cannot pause a VM. Stopping always destroys
   it; starting again always creates a new VM and reinstalls from the recipe.
2. **No environment snapshots.** The environment is rebuilt by `install.sh` on
   every start. If install time becomes a problem, caching is revisited later.
3. **Only user folders persist.** Small folders (configs, workflows) declared in
   the template are backed up per pod on your machine and restored on start.
4. **Artifacts belong to the client.** Generated outputs (images, files) must be
   downloaded by the client that produced them, through the service API or
   `cm pull`. Anything not downloaded is lost when the VM stops.
5. **The fallback shutdown is global.** `vm_watchdog.py` is embedded in the
   binary and installed on every VM. Templates never ship it.

## Template on disk

```
~/.config/colab-manager/templates/<id>/
  template.yaml   # metadata, hardware, user folders, contract, limits
  install.sh      # installs backend, models, dependencies (runs on every start)
  start.sh        # starts the service in the background and returns
```

### `template.yaml` reference

```yaml
id: image-studio
name: Image studio
description: Makes images with ComfyUI
icon: image                 # UI icon: image | chat | term
tint: warm                  # UI accent: warm | blue | sage
hardware: [l4, a100, g4, t4]  # supported hardware, preference order; one or more of
                              # t4, l4, g4, a100, h100, v5e1, v6e1 (TPU), cpu
high_mem: false             # Colab High-RAM shape; off by default, n/a for L4 and TPUs
user_folders:
  - /content/ComfyUI/user   # backed up per pod between sessions (≤ 200 MiB total)
secrets:                    # names stored in the OS keyring, injected as env vars
  - HF_TOKEN
contract:
  service: comfyui          # comfyui | openai | shell
  vm_port: 8188             # port the service listens on inside the VM
  local_port: 18188         # fixed local port of the bridge (pods may override)
  health: /system_stats     # path polled on the local port to declare ready
idle_minutes: 15            # auto-stop after this much inactivity
budget_per_session: 20      # max credits this pod may spend before being stopped
install_timeout_secs: 3600  # upper bound for install.sh (60..=7200)
health_timeout_secs: 600  # how long to wait for `health` after start.sh (30..=7200)
on_lost: notify             # notify | recreate — what to do if Colab kills the VM
typical_phases_secs: [10, 60, 0, 10]  # UI hints for allocation/install/restore/health
```

Fields not listed are optional except `id` and `hardware`. The CLI can create
and update templates from flags (`cm template create … --install-file …`) or
from a whole YAML file (`--from-yaml`).

### GPU selection

- A template with **one** GPU starts on it automatically.
- A template with **several** requires an explicit choice: `cm up/pod create
  --gpu l4` (or the pod's stored preference when restarting).
- The chosen GPU must be in `hardware` **and** in the GPUs Colab reports as
  available for your account (`eligible_gpus` in `cm status --json`). There is
  **no automatic fallback**: if Colab has no free unit of that GPU, the session
  ends `failed` instead of silently switching hardware or price.
- TPU tiers (`v5e1`, `v6e1`, allocated with `colab new --tpu ...`) are the
  exception: Colab's eligibility report covers GPUs, not TPU entitlement, so
  a template-supported TPU can always be chosen and an unentitled
  account fails at allocation. See `examples/templates/qwen4-vllm-tpu/`.

## Script contracts

- **`install.sh`:** runs on a fresh VM on every start, as root, with `/content`
  as the writable area. Must finish within `install_timeout_secs` and exit
  non-zero on failure (`set -euo pipefail` recommended). Use `HF_TOKEN`-style
  environment variables for the secrets the template declares.
- **`start.sh`:** must start the service in the background
  (`nohup <cmd> > /content/cm/service.log 2>&1 &`) and return within 120 s. It
  must **not** wait for the service to be healthy; the manager polls
  `contract.health` on the local bridge port.

## Lifecycle

**Start** (`cm up <id>`, `cm pod create`, `cm pod start`): first start and
restart are the same flow.

| # | Phase | Action |
|---|---|---|
| 0 | allocation | Create a VM with the chosen GPU; install the watchdog; inject secrets. |
| 1 | install | Run `install.sh`. |
| 2 | restore | If a local backup exists for this pod, upload it and extract it over `/`. |
| 3 | health_check | Run `start.sh`, open the tunnel and bridge, and poll `contract.health`. |

**Stop** (`cm down`, `cm pod stop`, idle, budget):
1. Back up the user folders to the local machine.
2. Destroy the VM (`colab stop`).

If the backup fails, the VM is still destroyed: budget protection wins over
config preservation. The previous backup is kept.

**Periodic backup:** every 10 minutes while a session is `ready` or `idle`.
This limits loss when the watchdog kills a VM after the manager disappears,
because in that case no stop-time backup can happen.

## Pods

A pod is the unit you actually run:

```bash
cm pod create my-comfy --template image-studio --gpu l4 --wait
cm pod list --json
cm pod start my-comfy --gpu a100     # restart on another GPU the template supports
cm pod stop my-comfy                 # backs up user folders, keeps saved files
cm pod delete my-comfy               # deletes the pod and its saved backups
```

Each pod has:

- its own Colab session (`cm-<pod-id>`), lifecycle and spend accounting;
- its own local bridge port (the template's `local_port` on first use, allocated
  from the template's range afterwards when several pods share a template);
- its own `userdata/<pod>/` backup directory, restored on start;
- a GPU preference remembered between restarts.

Deleting a pod leaves the template intact. Stopping a pod costs nothing while
off; its saved files stay on your machine.

## User folder backups

- Stored locally: `~/.local/share/colab-manager/userdata/<pod>/latest.tar.gz`,
  plus `previous.tar.gz` for one level of rollback.
- Transfer goes through `google-colab-cli` (`upload`/`download`). No Google
  Drive.
- Size limit: 200 MiB per backup. Bigger backups are rejected; the folders
  should contain configs, not outputs.

## Artifacts

| Service | How the client gets outputs |
|---|---|
| API services (ComfyUI, OpenAI-compatible) | Through the service API on the local bridge port (e.g. ComfyUI `/view`) |
| Shell / workbench | `cm pull <pod> <remote_path> <local_path>` |

Bridge traffic and `cm pull` count as activity, so idle shutdown does not stop
a VM in the middle of a download.

## Implementation specs

See [specs/README.md](specs/README.md).