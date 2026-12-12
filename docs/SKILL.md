---
name: colab-manager
description: Create and manage Google Colab VM profiles, setup scripts, leases, and local service bridges via `cm` (`colab-manager`). Use when creating profiles (e.g. ComfyUI, llama.cpp), starting/stopping GPU/CPU VMs, or inspecting credit usage.
---

# `cm` — Agent Operator Guide

`colab-manager` exposes each Colab profile on a fixed local port (`http://127.0.0.1:<port>`) and keeps VMs safe with idle auto-shutdown, per-session/daily credit caps, and an on-VM dead-man switch.

**Agents are the primary authors of profiles.** The Web UI lets the user inspect profiles, tune hardware/credit rules, and start/stop VMs, while agents create and update profile definitions + setup scripts via `cm` (or the HTTP API at `http://127.0.0.1:3840/api/v1`).

Print this guide at any time with:

```bash
cm skill
```

## Creating profiles (agent tools)

### 1. Create a profile + setup script in one command

Example — **ComfyUI** profile on L4 (fallback T4), bridged to `http://127.0.0.1:18188`:

```bash
cm profile create image-studio \
  --name "Image studio" \
  --description "Makes images with ComfyUI" \
  --gpu l4,t4 \
  --service comfyui \
  --local-port 18188 \
  --vm-port 8188 \
  --health /system_stats \
  --idle-minutes 10 \
  --budget 20 \
  --sync "New images" --sync "Workflows" \
  --setup-file ./comfyui-setup.sh \
  --json
```

You can also pass inline script text with `--setup-script '#!/usr/bin/env bash\n...'` or import a full YAML file with `cm profile create --from-yaml profile.yaml --json`.

Example — **llama.cpp / OpenAI-compatible** profile on A100 (fallback L4):

```bash
cm profile create chat-brain \
  --name "Chat brain" \
  --description "OpenAI-compatible llama.cpp server" \
  --gpu a100,l4 \
  --service openai \
  --local-port 18080 \
  --vm-port 8080 \
  --health /health \
  --idle-minutes 15 \
  --budget 40 \
  --setup-file ./llama-setup.sh \
  --json
```

### 2. Inspect, update, or delete profiles

```bash
cm profile list --json
cm profile show image-studio --json
cm profile update image-studio --gpu l4,t4 --idle-minutes 5 --budget 15 --json
cm profile update image-studio --setup-file ./updated-setup.sh --json
cm profile delete image-studio --json
```

## Running VMs & Leases

1. **Start a profile with a lease and block until ready:**
   ```bash
   cm up chat-brain --wait --timeout 600 --lease my-task --ttl 3600 --initiator opencode --json
   ```
   - While a lease is active, the VM will **not** idle-shutdown.
   - If the VM is already starting, `cm wait-ready chat-brain --timeout 600 --json` blocks until the health check passes.

2. **Use the local endpoint from the profile contract:**
   - OpenAI-compatible (`chat-brain`): `http://127.0.0.1:18080/v1`
   - ComfyUI (`image-studio`): `http://127.0.0.1:18188`
   - Shell profiles: `cm ssh <profile> -- <command>`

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

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `2` | Invalid arguments or profile not found |
| `3` | Blocked by spending limits (`min_balance_cu` or `daily_limit_cu`) |
| `4` | Timed out waiting for VM readiness (`cm wait-ready`) |
| `5` | Daemon unreachable or Colab runtime failure |

## Scale-to-zero integration (`llama-swap`)

```yaml
models:
  "colab/qwen-72b":
    proxy: "http://127.0.0.1:18080"
    cmd: "cm up chat-brain --wait --timeout 600 --initiator llama-swap"
```
