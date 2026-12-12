# SPEC-0005 — Artifact pull (`cm pull`)

- **Status:** Draft
- **Phase:** 5
- **Depends:** SPEC-0004

## Problem

Artifacts generated on the VM belong to the client and must be downloaded
before the VM stops. API services (ComfyUI, OpenAI-compatible) already expose
outputs through the bridge. Shell-style templates have no download path.

## Goals

- `cm pull` downloads a file or directory from the running VM to the local
  machine.
- A pull counts as activity for idle shutdown.
- The responsibility rule is documented for agents.

## Non-goals

- Automatic artifact collection on stop.
- Upload of arbitrary files to the VM.

## Design

### HTTP API

`POST /api/v1/sessions/{id}/pull`

Request:

```json
{ "remote_path": "/content/work/out", "local_path": "/home/user/out" }
```

Rules (violation → 400):
- `remote_path` is absolute, starts with `/content/`, contains no `..`.
- `local_path` is absolute.
- If `local_path` exists and is a file, reject with `"local_path exists"`. If
  it is a directory, it must be empty.

Errors: 404 if the template does not exist, 409 if no active session is in
`Ready` or `Idle`.

Response:

```json
{ "kind": "file" | "dir", "local_path": "/home/user/out", "size_bytes": 1234 }
```

### Flow (`ManagerState::pull(template_id, remote_path, local_path)`)

1. Call `record_bridge_activity(template_id, "pull")` before and after the
   transfer, so a long pull does not trigger idle shutdown.
2. `exec_bash` (180 s):

   ```bash
   p='<remote_path>'
   if [ -d "$p" ]; then
     tar -czf /content/cm/pull.tar.gz -C "$(dirname "$p")" "$(basename "$p")"
     echo "__CM_PULL=dir $(stat -c %s /content/cm/pull.tar.gz)"
   elif [ -f "$p" ]; then
     echo "__CM_PULL=file $(stat -c %s "$p")"
   else
     echo "__CM_PULL=missing"
   fi
   ```

   `remote_path` is inserted inside single quotes. Reject any `remote_path`
   containing `'` with 400 before this step.
3. `missing` → 404 `"remote path not found"`.
4. **file:** `download_file(session, <remote_path without leading '/'>, local_path)`.
5. **dir:** download `content/cm/pull.tar.gz` to a temp file in `<data_dir>`,
   create `local_path`, extract with the `tar` + `flate2` crates, stripping the
   top-level directory so its contents land directly in `local_path`. Delete
   the temp file and run `rm -f /content/cm/pull.tar.gz` on the VM. Reject
   archive entries with absolute paths or `..` components.
6. Pulls of the same template are serialized with the per-template lock from
   SPEC-0004.

Size limit: none enforced; log the size before downloading.

### CLI

`cm pull <template> <remote_path> [local_path] [--json]`

- `local_path` defaults to `./<basename of remote_path>`, resolved to an
  absolute path by the CLI before sending.
- Exit codes follow the existing CLI conventions (usage error for 400, runtime
  error for 404/409).

### Docs (`docs/SKILL.md`)

Add a section "Artifacts" stating:
- The VM is destroyed on stop; anything not downloaded is lost.
- API services: fetch outputs through the service API on the local port.
- Shell templates: use `cm pull`.
- Only `user_folders` are preserved, and they are for configs, not outputs.

## Acceptance

1. `cm pull workbench /content/work/a.txt /tmp/x/a.txt` produces the file
   locally with the same content.
2. `cm pull workbench /content/work` into an empty directory reproduces the
   directory's contents.
3. `cm pull workbench /content/nope` exits with a runtime error mentioning
   "not found".
4. `cm pull workbench /etc/passwd` exits with a usage error.
5. During a pull, the session's `last_use_at` is updated.

## Test plan

- Unit tests for path validation and for archive extraction rejecting `..`
  and absolute entries.
- Integration test with the mock client for file and directory pulls.

## Risks

- `colab download` throughput is unknown. Large artifacts may be slow; this is
  accepted until measured.
