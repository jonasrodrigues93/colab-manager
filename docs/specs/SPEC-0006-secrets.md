# SPEC-0006 — Secrets

- **Status:** Draft
- **Phase:** 6
- **Depends:** SPEC-0003

## Problem

`install.sh` and `start.sh` often need credentials (e.g. `HF_TOKEN` for gated
Hugging Face models). Today they would have to be written in plain text inside
the scripts, which are stored in the template and shown in the UI.

## Goals

- Store secret values in the OS keyring, never in template files, the
  database or logs.
- Templates reference secrets by name.
- Referenced secrets are available as environment variables to `install.sh`
  and `start.sh` on the VM.

## Non-goals

- Sharing secrets between machines.
- Injecting secrets into anything other than the two template scripts.
- A plain-text fallback when no keyring is available.

## Design

### Names

- Regex: `^[A-Z][A-Z0-9_]{0,63}$`.
- The prefix `CM_` is reserved; names starting with it are rejected.

### Storage (`crates/cm-core/src/secrets.rs`, new)

- Values: OS keyring through the `keyring` crate, service `colab-manager`,
  account = secret name.
- Name index: `<config_dir>/secrets.yaml`, holding only
  `names: [HF_TOKEN, ...]` (the keyring cannot list entries). Written
  atomically. Values never appear in this file.
- Functions:
  - `set_secret(name, value)`: validate name; value must be non-empty and
    ≤ 8 KiB; write to the keyring, then add the name to the index.
  - `get_secret(name) -> Result<String>`: keyring read. Missing entry →
    `CmError::SecretNotFound(name)`.
  - `delete_secret(name)`: delete from the keyring (ignore "not found"), then
    remove from the index.
  - `list_secrets() -> Vec<SecretInfo { name, used_by: Vec<template_id> }>`.
- Keyring unavailable (e.g. no Secret Service on a headless Linux) →
  `CmError::Keyring("<backend error>. Install and unlock a Secret Service provider (e.g. gnome-keyring).")`.

### Template field

Add to `Template` (SPEC-0002 model):

```rust
#[serde(default)]
pub secrets: Vec<String>,   // secret names, validated with the name regex
```

`save_template` validates each name's format. It does **not** require the
secret to exist yet.

### Injection on start

In `run_setup_pipeline`, before Allocation:

1. Resolve every name in `template.secrets` with `get_secret`. If any fails →
   the start request fails immediately with `CmError::SecretNotFound` and no VM
   is created (no CU spent). `cm up` returns a usage error naming the missing
   secrets.

After the watchdog bootstrap and before Install:

2. Write a local temp file (mode `0600`, `create_new`) containing one line per
   secret: `export NAME='<value with every ' replaced by '\''>'`.
3. `upload_file(session, temp, "content/cm/secrets.env")`, then delete the temp
   file in all cases (success or error).
4. `exec_bash`: `chmod 600 /content/cm/secrets.env`.

In `run_script` (SPEC-0003), when `template.secrets` is non-empty, the wrapper
runs the script as:

```bash
( set -a; . /content/cm/secrets.env; set +a; /content/cm/<name>.sh ) > /content/cm/<name>.log 2>&1
```

### Redaction

Every string appended to the template log from VM output (`run_script`
output, error messages) passes through `redact(text, &values)`, which replaces
every occurrence of each secret value with `***`. Values shorter than 4
characters are not redacted (to avoid mangling output); `set_secret` logs a
warning for such values.

### CLI

- `cm secret set <NAME>`: reads the value from stdin (no echo when stdin is a
  TTY, using `rpassword`). The value is never accepted as an argument.
- `cm secret list [--json]`: names and the templates using them.
- `cm secret delete <NAME>`.
- `cm template create/update --secret <NAME>` (repeatable; on `update`,
  replaces the list when given at least once).

### HTTP API

- `GET /api/v1/secrets` → `[{"name": "...", "used_by": ["..."]}]`.
- `PUT /api/v1/secrets/{name}` with body `{"value": "..."}` → 204.
- `DELETE /api/v1/secrets/{name}` → 204.
- No endpoint ever returns a value.

### UI

- A "Secrets" section in settings: list of names with "used by", a form to
  set a value (password input) and a delete button.
- Template edit page: multi-select of existing secret names.

### Docs

`docs/SKILL.md`: how agents declare `secrets` in a template and how scripts
read them (`$HF_TOKEN`). Agents must ask the user to run `cm secret set`; they
must never receive or write secret values themselves.

## Acceptance

1. `printf 'abc123' | cm secret set HF_TOKEN` then `cm secret list --json`
   shows `HF_TOKEN` and no value.
2. A template with `secrets: [HF_TOKEN]` and `install.sh` running
   `echo "token=$HF_TOKEN"` starts, and `cm logs` shows `token=***`.
3. A template referencing an unset secret fails `cm up` before any VM is
   created.
4. `grep -r abc123 ~/.config/colab-manager ~/.local/share/colab-manager`
   returns nothing.
5. `/content/cm/secrets.env` on the VM has mode `0600`.

## Test plan

- Unit tests: name validation, shell quoting of values containing `'`,
  `redact`.
- Use a mock keyring backend in tests (`keyring::set_default_credential_builder`
  with the crate's mock).
- Integration test: start with a missing secret fails without calling
  `new_session` on the mock client.

## Risks

- The VM is a shared Google-hosted machine. Anything running on it can read
  the secrets for the session lifetime. Document this in `docs/SKILL.md`.
- Headless Linux without a Secret Service cannot store secrets; this is
  reported as an error by design.
