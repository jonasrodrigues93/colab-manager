# Templates

A **template** is the recipe for a Colab VM environment: which hardware it runs
on, how it is installed, how its service starts, and which user folders survive
between sessions. It replaces the former "profile" concept.

## Principles

1. **The VM is disposable.** Colab cannot pause a VM. Stopping always destroys
   it; starting again always creates a new VM and reinstalls from the recipe.
2. **No environment snapshots.** The environment is rebuilt by `install.sh` on
   every start. If install time becomes a problem, caching is revisited later.
3. **Only user folders persist.** Small folders (configs, workflows) declared in
   the template are backed up on the user's machine and restored on start.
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

```yaml
id: image-studio
name: Image studio
description: Makes images with ComfyUI
icon: image
tint: warm
hardware: [l4, t4]          # preference order; first available wins
high_mem: false
user_folders:
  - /content/ComfyUI/user
contract:
  service: comfyui
  vm_port: 8188
  local_port: 18188
  health: /system_stats
idle_minutes: 10
budget_per_session: 20
install_timeout_secs: 1800
```

## Lifecycle

**Start** (`cm up <id>`): first start and restart are the same flow.

| # | Phase | Action |
|---|---|---|
| 0 | allocation | Create a VM with the first available tier in `hardware`. Install the watchdog. |
| 1 | install | Run `install.sh`. |
| 2 | restore | If a local backup exists, upload it and extract it over `/`. |
| 3 | health_check | Run `start.sh`, open the tunnel and bridge, and poll `contract.health`. |

**Stop** (`cm down`, idle, budget):
1. Back up the user folders to the local machine.
2. Destroy the VM.

If the backup fails, the VM is still destroyed: budget protection wins over
config preservation. The previous backup is kept.

**Periodic backup:** every 10 minutes while a session is `ready` or `idle`.
This limits loss when the watchdog kills a VM after the manager disappears,
because in that case no stop-time backup can happen.

## User folder backups

- Stored locally: `~/.local/share/colab-manager/userdata/<id>/latest.tar.gz`,
  plus `previous.tar.gz` for one level of rollback.
- Transfer goes through `google-colab-cli` (`upload`/`download`). No Google
  Drive.
- Size limit: 200 MiB per backup. Bigger backups are rejected; the folders
  should contain configs, not outputs.

## Artifacts

| Service | How the client gets outputs |
|---|---|
| API services (ComfyUI, OpenAI-compatible) | Through the service API on the local bridge port (e.g. ComfyUI `/view`) |
| Shell / workbench | `cm pull <id> <remote_path> <local_path>` |

Bridge traffic and `cm pull` count as activity, so idle shutdown does not stop
a VM in the middle of a download.

## Implementation specs

See [specs/README.md](specs/README.md).
