# colab-manager

Local manager for Google Colab VMs built with **Rust 1.100.1** and **Topcoat 0.12.1**.

## Architecture

- **`colab-managerd`** (`crates/cm-web`): Local daemon serving the Topcoat Web UI (`http://127.0.0.1:3840`), the `/api/v1/*` JSON/SSE API, local HTTP/WebSocket bridges (`cm-bridge`), keepalive heartbeats for the on-VM dead-man switch (`vm_watchdog.py`), usage sampling, and idle/budget enforcement.
- **`cm`** (`crates/cm-cli`): Agent-first CLI communicating with `colab-managerd` (supports `--json` and deterministic exit codes).
- **`cm-core`**, **`cm-colab`**, **`cm-bridge`**: Domain models/SQLite/YAML templates, `google-colab-cli` adapter + watchdog, and local port forwarding bridge.

## Build & Run

```bash
cargo build --workspace
# Start daemon + Web UI (http://127.0.0.1:3840)
cargo run --bin colab-managerd

# Or use the CLI (auto-starts daemon if needed)
cargo run --bin cm -- status
cargo run --bin cm -- up workbench --wait --json
```

See [docs/PROJECT.md](docs/PROJECT.md) for architecture details and [docs/SKILL.md](docs/SKILL.md) for agent integration.
