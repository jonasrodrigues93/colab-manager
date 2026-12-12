# SPEC-0002 — Template directory format

- **Status:** Draft
- **Phase:** 2
- **Depends:** SPEC-0001

## Problem

A template is currently a single YAML file plus one setup script stored
elsewhere. Several fields (`pre_stop_sync`, `on_ready`, `pre_stop`) look
functional but do nothing. A template must be one self-contained directory.

## Goals

- One directory per template holding `template.yaml`, `install.sh`, `start.sh`.
- The `Template` model only holds fields the pipeline actually uses.
- CLI, API and UI read and write the new format.

## Non-goals

- Executing the new scripts (SPEC-0003).
- Backups (SPEC-0004).

## Design

### Layout

```
<config_dir>/templates/<id>/
  template.yaml
  install.sh
  start.sh
```

- `<id>` follows the existing id rules (kebab-case, ≤ 64 chars).
- A directory without `template.yaml` is skipped by `load_all_templates` with a
  `warn!` log.
- `install.sh` and `start.sh` are optional on disk. A missing file means
  "nothing to run" for that step.
- Remove `AppPaths::scripts_dir` and the `<config_dir>/setup` directory
  creation.

### Model (`crates/cm-core/src/models.rs`)

```rust
pub struct Template {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default = "default_tint")]
    pub tint: String,
    pub hardware: Vec<GpuTier>,          // was `gpu`
    #[serde(default)]
    pub high_mem: bool,
    #[serde(default)]
    pub user_folders: Vec<String>,       // new
    pub contract: ServiceContract,
    pub idle_minutes: u32,
    pub budget_per_session: f64,
    #[serde(default = "default_install_timeout")]
    pub install_timeout_secs: u64,       // new, default 1800
    #[serde(default = "default_typical_phases")]
    pub typical_phases_secs: [u64; 4],
}
```

Removed fields: `setup`, `pre_stop_sync`, `on_ready`, `pre_stop`.
Rename `primary_gpu()` to `primary_hardware()`.

### Validation (`save_template` and `load_template`)

Existing rules stay. Added rules for `user_folders`; any violation returns
`CmError::Validation` with the offending path in the message:

1. At most 16 entries.
2. Each entry is an absolute path starting with `/content/`.
3. No entry contains `..`, `//`, whitespace, or any of `'"$\`;&|<>*?`.
4. No trailing `/`.
5. No duplicates, and no entry is a prefix-directory of another
   (`/content/a` and `/content/a/b` together are rejected).
6. No entry equals or is inside `/content/cm` (reserved for the manager).

`install_timeout_secs` must be in `60..=7200`.

### Storage functions (`crates/cm-core/src/templates.rs`)

| Function | Behavior |
|---|---|
| `template_dir(templates_dir, id) -> PathBuf` | `<templates_dir>/<id>` |
| `load_all_templates(templates_dir)` | Reads `<dir>/*/template.yaml`, sorted by id |
| `load_template(templates_dir, id)` | `TemplateNotFound` if `template.yaml` missing |
| `save_template(templates_dir, &Template)` | Validates, creates the dir, writes `template.yaml` atomically (tmp + rename) |
| `delete_template(templates_dir, id)` | Removes the whole template directory |
| `read_script(templates_dir, id, kind) -> Option<String>` | `kind` ∈ {`Install`, `Start`} |
| `write_script(templates_dir, id, kind, content)` | Atomic write; sets mode `0755`; template must exist |

`ScriptKind` is a new enum `{ Install, Start }` with file names `install.sh`
and `start.sh`.

The YAML `id` field must equal the directory name. On mismatch,
`load_template` returns `CmError::Validation`.

### Seed templates

`ensure_default_templates` writes the three existing defaults (`workbench`,
`image-studio`, `chat-brain`) when `templates_dir` has no template. Mapping:
`gpu` → `hardware`, `user_folders` empty for all three, and placeholder
scripts:

- `install.sh`: `#!/usr/bin/env bash` + `set -euo pipefail` + a comment saying
  what to install.
- `start.sh`: same header + a comment saying the service must be started in
  the background (e.g. `nohup ... &`) and the script must return.

### CLI (`cm template`)

- `create` / `update`: remove `--setup`, `--setup-script`, `--setup-file`,
  `--on-ready`, `--pre-stop`, `--sync`. Rename `--gpu` to `--hardware`. Add:
  - `--user-folder <path>` (repeatable; on `update`, replaces the whole list
    when given at least once)
  - `--install-file <path>` / `--start-file <path>`: copy a local file into
    the template.
  - `--install-timeout <secs>`
- `--from-yaml <file>` stays and accepts the new schema.
- New: `cm template script <id> <install|start>` prints the script.

### HTTP API

- Remove `GET/PUT /api/v1/templates/{id}/setup`.
- Add `GET /api/v1/templates/{id}/scripts/{kind}` → `{"kind": "...", "content": "..." | null}`.
- Add `PUT /api/v1/templates/{id}/scripts/{kind}` with body `{"content": "..."}`.
- `{kind}` ∈ {`install`, `start`}; any other value → 400.

### UI (`crates/cm-web/src/templates.rs`)

- Remove the setup script path field and the pre-stop sync checkboxes.
- Add a "User folders" editor: one path per line in a textarea; validated with
  the rules above on save.
- Add two textareas: "install.sh" and "start.sh", saved through the same save
  action as the form.
- Rename the "GPU" label to "Hardware".
- The YAML preview reflects the new fields.

### Docs

Update `docs/SKILL.md` examples to the new flags and layout.

## Acceptance

1. `cm template create demo --hardware cpu --user-folder /content/work --install-file ./i.sh --start-file ./s.sh --json`
   creates `templates/demo/{template.yaml,install.sh,start.sh}`, and both
   scripts have mode `0755`.
2. `--user-folder /etc` fails with exit code for usage errors and a message
   naming `/etc`.
3. `cm template delete demo` removes the directory.
4. A fresh config dir gets the three seed templates in the new layout.
5. The UI saves user folders and both scripts; reloading the page shows them.

## Test plan

Unit tests in `templates.rs`:
- Round-trip save/load of a template with user folders.
- Each `user_folders` validation rule rejects one invalid example.
- `id` mismatch between YAML and directory is rejected.
- `write_script` sets mode `0755`.

Integration test: create a template through the API, PUT both scripts, GET
them back.

## Risks

- None beyond the size of the UI change.
