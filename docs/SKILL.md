---
name: colab-manager
description: Create and manage Google Colab VM templates, setup scripts, leases, and local service bridges via `cm` (`colab-manager`). Use when creating templates (e.g. ComfyUI, llama.cpp), starting/stopping GPU/CPU VMs, or inspecting credit usage.
---

# `cm` — Agent Operator Guide

`colab-manager` exposes each Colab template on a fixed local port (`http://127.0.0.1:<port>`) and keeps VMs safe with idle auto-shutdown, per-session/daily credit caps, and an on-VM dead-man switch.

**Agents are the primary authors of templates.** The Web UI lets the user inspect templates, tune hardware/credit rules, and start/stop VMs, while agents create and update template definitions + setup scripts via `cm` (or the HTTP API at `http://127.0.0.1:3840/api/v1`).

Print this guide at any time with:

```bash
cm skill
```

## Creating templates (agent tools)

Templates live as self-contained directories under `~/.config/colab-manager/templates/<id>/`:

```text
~/.config/colab-manager/templates/<id>/
  template.yaml
  install.sh
  start.sh
```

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

You can also import a full YAML file with `cm template create --from-yaml template.yaml --json`.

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

## Running VMs & Leases

1. **Start a template with a lease and block until ready:**
   ```bash
   cm up chat-brain --gpu a100 --wait --timeout 600 --lease my-task --ttl 3600 --initiator opencode --json
   ```
   - `--gpu` picks one of the template's supported GPUs (`hardware`). It is required when the template supports several, optional when it supports one. A GPU the template does not support, or that the Colab account cannot get (`eligible_gpus` in `cm status --json`), fails with exit code `2` before any VM is created. There is no fallback: if Colab has no free unit of that GPU, the session ends `failed`.
   - While a lease is active, the VM will **not** idle-shutdown.
   - If the VM is already starting, `cm wait-ready chat-brain --timeout 600 --json` blocks until the health check passes.

2. **Use the local endpoint from the template contract:**
   - OpenAI-compatible (`chat-brain`): `http://127.0.0.1:18080/v1`
   - ComfyUI (`image-studio`): `http://127.0.0.1:18188`
   - Shell templates: `cm ssh <template> -- <command>`

3. **Inspect logs & status:**
   ```bash
   cm status chat-brain --json
   cm logs chat-brain -f
   ```

4. **Release your lease or stop explicitly when finished:**
   ```bash
   cm lease list --json
   cm lease release <lease_id> --json
   cm down chat-brain --json
   ```

5. **Handle external Colab preemption (`lost` state):**
   - Colab may terminate a runtime externally (preemption or session timeout). When detected, the session transitions to `lost` (`cm wait-ready` exits non-zero with `"session lost: ended by Colab"`, and `cm status <id> --json` reports `last_outcome: "lost"`).
   - **Never assume in-progress VM state or running inference survived a `lost` event.** Re-run `cm up <id> --wait ...` if recovery (`on_lost: recreate`) is not enabled on the template, and retry your work cleanly.

## Artifacts

- The Colab VM is destroyed on stop; **anything not downloaded is lost.**
- **API services** (ComfyUI, OpenAI-compatible): fetch outputs through the service API on the local port (e.g. ComfyUI `/view`).
- **Shell templates:** use `cm pull <template> <remote_path> [local_path] --json` to download generated files or directories before `cm down`.
- Only `user_folders` declared in the template are preserved across sessions, and they are for configs/workflows, not large generated outputs.

## Secrets

- Templates can declare required credentials by name (`secrets: [HF_TOKEN]` or `--secret HF_TOKEN`).
- Secrets are stored in the user's OS keyring (`cm secret set HF_TOKEN`, reading from stdin), never in template YAML, SQLite, or logs.
- **Agents must never ask for, receive, or write secret values.** Ask the user to run `cm secret set <NAME>` directly.
- On start, referenced secrets are injected into `install.sh` and `start.sh` as environment variables (e.g. `$HF_TOKEN`) via `/content/cm/secrets.env` (mode `0600`), and secret values are redacted (`***`) from logs.
- Note: the Colab VM is a shared Google-hosted machine; anything running on the VM can read injected secrets for the lifetime of that session.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `2` | Invalid arguments or template not found |
| `3` | Blocked by spending limits (`min_balance_cu` or `daily_limit_cu`) |
| `4` | Timed out waiting for VM readiness (`cm wait-ready`) |
| `5` | Daemon unreachable or Colab runtime failure |

## Scale-to-zero integration (`llama-swap`)

`cm attach <template> [--gpu <gpu>] [--down-on-exit] [--ttl 120]` turns a template into a supervised foreground process suitable for `llama-swap`:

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
