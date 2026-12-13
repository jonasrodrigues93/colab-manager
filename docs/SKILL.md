---
name: colab-manager
description: Create and manage Google Colab VM templates and persistent pods, setup scripts, leases, and local service bridges via `cm` (`colab-manager`). Use when creating templates (e.g. ComfyUI, llama.cpp), starting/stopping GPU/CPU VMs, pulling artifacts, or inspecting credit usage.
---

# `cm` — Agent Operator Guide

`colab-manager` runs Google Colab VMs as a local fleet. It exposes each running
template/pod on a fixed local port (`http://127.0.0.1:<port>`) and keeps VMs
safe with idle auto-shutdown, per-session/daily/monthly credit caps, and an
on-VM dead-man switch that releases the VM if your computer goes quiet.

**Agents are the primary authors of templates.** The Web UI lets the user
inspect templates, tune hardware/credit rules, and start/stop pods, while
agents create and update template definitions + setup scripts via `cm` (or the
HTTP API at `http://127.0.0.1:3840/api/v1`, see `docs/API.md`).

Print this guide at any time with:

```bash
cm skill
```

Everything below accepts `--json` for machine-readable output. The CLI
auto-starts the daemon (`colab-managerd`) when it is not running.

## Mental model

- **Template** = recipe on disk (`~/.config/colab-manager/templates/<id>/`:
  `template.yaml`, `install.sh`, `start.sh`). VMs are disposable: every start
  reruns `install.sh` from scratch.
- **Pod** = persistent deployment of a template. It owns the VM session, a
  local port, a GPU preference and its own saved user folders. Run things as
  pods; `cm up <template>` is shorthand that starts (or creates) the pod named
  after the template.
- **Lease** = an ownership claim that prevents idle shutdown while a task runs.
- **Local bridge** = the service is reachable at the template's/pod's local
  port; every request through it counts as activity.

## Creating templates (agent tools)

### 1. Create a template + scripts in one command

Example — **ComfyUI** template supporting L4 and T4, bridged to `http://127.0.0.1:18188`:

```bash
cm template create image-studio \
  --name "Image studio" \
  --description "Makes images with ComfyUI" \
  --hardware l4,t4 \
  --user-folder /content/ComfyUI/user \
  --service comfyui \
  --local-port 18188 \
  --vm-port 8188 \
  --health /system_stats \
  --idle-minutes 10 \
  --budget 20 \
  --install-timeout 1800 \
  --install-file ./comfyui-install.sh \
  --start-file ./comfyui-start.sh \
  --json
```

You can also import a full YAML file with `cm template create --from-yaml template.yaml --json`
(field reference: `docs/TEMPLATES.md`).

Example — **llama.cpp / OpenAI-compatible** template supporting A100 and L4:

```bash
cm template create chat-brain \
  --name "Chat brain" \
  --description "OpenAI-compatible llama.cpp server" \
  --hardware a100,l4 \
  --service openai \
  --local-port 18080 \
  --vm-port 8080 \
  --health /health \
  --idle-minutes 15 \
  --budget 40 \
  --install-file ./llama-install.sh \
  --start-file ./llama-start.sh \
  --json
```

### 2. Inspect, update, or delete templates

```bash
cm template list --json
cm template show image-studio --json
cm template script image-studio install
cm template update image-studio --hardware l4,t4 --idle-minutes 5 --budget 15 --json
cm template update image-studio --install-file ./updated-install.sh --json
cm template delete image-studio --json
```

### Script contracts

- **`install.sh`:** Runs on a fresh VM on every start, as root, with `/content` as a writable area. Must finish within `install_timeout_secs` (default 1800 s) and exit non-zero on failure (`set -euo pipefail` recommended).
- **`start.sh`:** Must start the service in the background (`nohup <cmd> > /content/cm/service.log 2>&1 &`) and return within 120 s. It must not wait for the service to be healthy; the manager polls `contract.health`.
- Secrets declared in the template (`secrets: [HF_TOKEN]`) are available as env vars inside both scripts.

## Running pods

1. **Deploy and block until ready:**
   ```bash
   cm pod create my-comfy --template image-studio --gpu l4 --wait --timeout 600 --json
   ```
   - `--gpu` picks one of the template's supported GPUs (`hardware`). It is required when the template supports several, optional when it supports one. A GPU the template does not support, or that the Colab account cannot get (`eligible_gpus` in `cm status --json`), fails with exit code `2` before any VM is created. There is no fallback: if Colab has no free unit of that GPU, the session ends `failed`.
   - While a lease is active, the VM will **not** idle-shutdown: add `--lease my-task --ttl 3600`, or acquire one later with `cm lease acquire`.

2. **Restart / manage existing pods:**
   ```bash
   cm pod list --json
   cm pod start my-comfy --gpu a100 --wait --json   # restart (GPU must be supported)
   cm pod stop my-comfy --json                     # backs up user folders, VM destroyed
   cm pod delete my-comfy --json                   # removes pod + saved files
   ```

3. **Use the local endpoint from the template contract:**
   - OpenAI-compatible (`chat-brain`): `http://127.0.0.1:18080/v1`
   - ComfyUI (`image-studio`): `http://127.0.0.1:18188`
   - Shell templates: `cm ssh <pod> -- <command>`
   - `cm wait-ready <id> --timeout 600 --json` blocks until the health check passes (use it instead of polling).

4. **Inspect logs & status:**
   ```bash
   cm status my-comfy --json
   cm logs my-comfy -f          # follow setup/bridge logs (SSE)
   ```

5. **Release your lease or stop explicitly when finished:**
   ```bash
   cm lease list --json
   cm lease release <lease_id> --json
   cm pod stop my-comfy --json
   ```

6. **Handle external Colab preemption (`lost` state):**
   - Colab may terminate a runtime externally (preemption or session timeout). When detected, the session transitions to `lost` (`cm wait-ready` exits non-zero with `"session lost: ended by Colab"`, and `cm status <id> --json` reports `last_outcome: "lost"`).
   - **Never assume in-progress VM state or running inference survived a `lost` event.** Re-run `cm pod start`/`cm up` if recovery (`on_lost: recreate`) is not enabled on the template, and retry your work cleanly.

7. **Keep it alive on purpose:** `cm extend <pod> --minutes 60`.

## Artifacts

- The Colab VM is destroyed on stop; **anything not downloaded is lost.**
- **API services** (ComfyUI, OpenAI-compatible): fetch outputs through the service API on the local port (e.g. ComfyUI `/view`).
- **Shell templates:** use `cm pull <pod> <remote_path> [local_path] --json` to download generated files or directories before stopping.
- Only `user_folders` declared in the template are preserved across sessions (per pod), and they are for configs/workflows, not large generated outputs. `cm backup <pod>` forces an immediate backup.

## Secrets

- Templates can declare required credentials by name (`secrets: [HF_TOKEN]` or `--secret HF_TOKEN`).
- Secrets are stored in the user's OS keyring (`cm secret set HF_TOKEN`, reading from stdin), or in the daemon's SQLite database when `CM_SECRETS_BACKEND=sqlite` (the Docker default); never in template YAML or logs.
- **Agents must never ask for, receive, or write secret values.** Ask the user to run `cm secret set <NAME>` directly.
- On start, referenced secrets are injected into `install.sh` and `start.sh` as environment variables (e.g. `$HF_TOKEN`) via `/content/cm/secrets.env` (mode `0600`), and secret values are redacted (`***`) from logs.
- Note: the Colab VM is a shared Google-hosted machine; anything running on the VM can read injected secrets for the lifetime of that session.

## Auth & account

- `cm login` prints a Google URL; the user opens it and pastes the code back (or use the Web UI's sign-in, which redirects automatically on `localhost` and asks for the code when the daemon is on another machine).
- `cm status --json` reports `auth_authenticated` and `eligible_gpus`; `cm usage --refresh` refreshes balance/rate.
- `cm logout` clears the managed credentials file.

## Spending limits

- `cm limits show --json` / `cm limits set --min-balance 20 --daily-limit 15 --monthly off --month-start-day 1`.
- Limits are checked **before every start** (exit code `3` when blocked) and **continuously** while running (session cap `budget_per_session`, daily, monthly). When exceeded, the pod is stopped automatically.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `2` | Invalid arguments or template/pod not found |
| `3` | Blocked by spending limits (`min_balance_cu` or `daily_limit_cu`) |
| `4` | Timed out waiting for VM readiness (`cm wait-ready`) |
| `5` | Daemon unreachable or Colab runtime failure |

## Scale-to-zero integration (`llama-swap`)

`cm attach <template-or-pod> [--gpu <gpu>] [--down-on-exit] [--ttl 120]` turns a
template into a supervised foreground process suitable for `llama-swap`:

1. Starts the VM (or reuses an existing active session), waits until `contract.health` passes, acquires a renewable lease (`attach:<pid>`), and prints the local endpoint URL to stdout.
2. Renews the lease in a loop every `ttl / 3` seconds so the VM will not idle-shutdown while `llama-swap` keeps the model loaded. If the VM stops or is lost on Colab, `cm attach` exits with code `1`.
3. On `SIGTERM` / `SIGINT` (when `llama-swap` unloads the model after its own `ttl` expires), releases the lease and—with `--down-on-exit`—stops the VM immediately if no other leases remain.

Example `llama-swap` `config.yaml`:

```yaml
healthCheckTimeout: 600

models:
  "colab/qwen-72b":
    proxy: "http://127.0.0.1:18080"
    cmd: "cm attach chat-brain --gpu a100 --down-on-exit --ttl 120"
    checkEndpoint: "/health"
    ttl: 900
```

## Rules of thumb for agents

- Prefer pods for anything you will use more than once; they keep files and port stable.
- Always pass `--gpu` when the template supports several GPUs.
- Always `--wait` (or `cm wait-ready`) before using a service; do not poll `cm status` in a loop.
- Download artifacts (`cm pull` or the service API) **before** stopping the pod.
- Never read, echo or store secret values; never ask the user to paste one into chat.
- After a `lost` event, treat the VM as gone and start clean.