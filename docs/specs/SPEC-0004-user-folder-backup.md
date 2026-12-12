# SPEC-0004 — User folder backup and restore

- **Status:** Draft
- **Phase:** 4
- **Depends:** SPEC-0003

## Problem

User configs and workflows created on the VM are lost when the VM stops.

## Goals

- Back up `template.user_folders` to the local machine on stop, periodically,
  and on demand.
- Restore the latest backup on start, after `install.sh` and before `start.sh`.

## Non-goals

- Google Drive storage.
- Backing up generated artifacts (SPEC-0005 covers pulling them).
- Multiple backup versions beyond `latest` + `previous`.

## Design

### Constants (`manager.rs`)

```rust
const USERDATA_BACKUP_INTERVAL_SECS: u64 = 600;
const USERDATA_MAX_BYTES: u64 = 200 * 1024 * 1024;
const USERDATA_REMOTE_ARCHIVE: &str = "/content/cm/userdata.tar.gz";
const USERDATA_REMOTE_REL: &str = "content/cm/userdata.tar.gz"; // same convention as REMOTE_HEARTBEAT_REL
```

### Local storage

- Directory: `<data_dir>/userdata/<template_id>/` (add `AppPaths::userdata_dir`
  = `<data_dir>/userdata`).
- Files: `latest.tar.gz`, `previous.tar.gz`.
- Write sequence for a new backup:
  1. Download to `latest.tar.gz.tmp`.
  2. Verify: file size > 0 and ≤ `USERDATA_MAX_BYTES`, and the first two bytes
     are the gzip magic `1f 8b`. On failure delete the tmp file and return an
     error.
  3. If `latest.tar.gz` exists, rename it to `previous.tar.gz` (overwriting).
  4. Rename `latest.tar.gz.tmp` to `latest.tar.gz`.
- `delete_template` does **not** delete the userdata directory.

### New `ColabClient` method

```rust
fn download_file<'a>(
    &'a self,
    session_name: &'a str,
    remote_rel_path: &'a str,
    local_path: &'a Path,
) -> BoxFuture<'a, Result<()>>;
```

`CliColabClient`: runs `colab download -s <session> <remote_rel_path> <local_path>`
with a 600 s timeout.

### Backup (`ManagerState::backup_user_folders(&template, &session, trigger)`)

`trigger` ∈ {`Stop`, `Periodic`, `Manual`}.

1. If `template.user_folders` is empty → return `Ok(None)`.
2. Acquire a per-template `tokio::sync::Mutex` (stored in a
   `HashMap<String, Arc<Mutex<()>>>` on `ManagerState`). If `trigger ==
   Periodic` and the lock is held, skip and return `Ok(None)`. Otherwise wait.
3. Run through `exec_bash` (180 s timeout):

   ```bash
   set -e
   paths=()
   for p in <folder1> <folder2> ...; do [ -e "$p" ] && paths+=("${p#/}"); done
   if [ ${#paths[@]} -eq 0 ]; then echo "__CM_BACKUP=empty"; exit 0; fi
   tar -czf /content/cm/userdata.tar.gz -C / "${paths[@]}"
   echo "__CM_BACKUP=$(stat -c %s /content/cm/userdata.tar.gz)"
   ```

   Folder paths are inserted unquoted; they are safe by the validation rules of
   SPEC-0002.
4. Parse `__CM_BACKUP=`:
   - `empty` → log `"backup: no user folders exist yet; skipping"`, return
     `Ok(None)`. Keep the existing local backup.
   - Size > `USERDATA_MAX_BYTES` → error `"backup too large: <n> bytes (limit 200 MiB)"`.
   - Missing marker → error.
5. `download_file` to the tmp path, then the write sequence above.
6. Log `"backup saved (<trigger>, <size> bytes)"` and return `Ok(Some(size))`.

### Restore (`restore_user_folders`, replaces the SPEC-0003 stub)

1. If `user_folders` is empty or `<userdata>/<id>/latest.tar.gz` does not
   exist → return `Ok(())`.
2. If the start request has `no_restore = true` → log `"restore skipped by
   request"` and return `Ok(())`.
3. `upload_file(session, latest.tar.gz, USERDATA_REMOTE_REL)`.
4. `exec_bash`: `tar -xzf /content/cm/userdata.tar.gz -C / && rm -f /content/cm/userdata.tar.gz && echo __CM_RESTORE=ok`.
5. Missing `__CM_RESTORE=ok` or any error → `fail_session` with message
   `"restore failed: <error>. Retry with --no-restore to start without your files."`.

### Triggers

| Trigger | Where | On failure |
|---|---|---|
| Stop | `stop_template`, after the state becomes `Stopping` and before the bridge/tunnel are stopped | Record an `EventKind::Err` event `"Backup failed"` with the error, then continue the stop |
| Periodic | New background loop in `spawn_background_loops`, every `USERDATA_BACKUP_INTERVAL_SECS`, for each active session in `Ready` or `Idle` whose template has user folders | Log the error, no event |
| Manual | API and CLI below | Return the error to the caller |

The periodic loop must not count as activity: it does not touch `last_use_at`.

### `no_restore` on start

- `start_template` gets a `no_restore: bool` parameter, carried into the
  pipeline.
- API `POST /api/v1/sessions/{id}/up` accepts optional JSON `"no_restore": true`.
- CLI `cm up <template> --no-restore`.

### Manual backup

- API `POST /api/v1/sessions/{id}/backup` → `{"saved": bool, "size_bytes": n | null}`.
  Returns 409 if there is no active session in `Ready` or `Idle`.
- CLI `cm backup <template> [--json]`.

### Status / UI

- Add to `TemplateView`: `last_backup_at: Option<DateTime<Utc>>` (mtime of
  `latest.tar.gz`) and `last_backup_bytes: Option<u64>`.
- UI template card and detail page show "Last backup: <relative time>
  (<size>)" or "No backup yet". Hidden when `user_folders` is empty.
- UI detail page has a "Back up now" button, enabled only when the session is
  `Ready` or `Idle`.

## Acceptance

1. Template with `user_folders: [/content/work]`. Start it, create
   `/content/work/a.txt` via `cm ssh`, run `cm down`. `latest.tar.gz` exists
   locally and contains `content/work/a.txt`.
2. `cm up` again: `/content/work/a.txt` exists on the new VM before `start.sh`
   runs.
3. A second `cm down` moves the first backup to `previous.tar.gz`.
4. With a folder larger than 200 MiB, `cm down` still stops the VM, records a
   "Backup failed" event, and leaves `latest.tar.gz` unchanged.
5. A corrupted `latest.tar.gz` makes `cm up` fail with the `--no-restore` hint;
   `cm up --no-restore` succeeds.
6. With a running session, after 10 minutes a periodic backup appears in the
   logs and `last_use_at` is unchanged.

## Test plan

- Mock client: implement `download_file` by copying a fixture `.tar.gz`; record
  calls.
- Unit tests: backup output parser (`empty`, size, oversize, missing marker);
  write sequence (rotation, tmp cleanup on bad gzip magic).
- Integration test: start → down with user folders → assert `download_file`
  called and `latest.tar.gz` exists; start again → assert `upload_file` called
  with `USERDATA_REMOTE_REL` before the `start` script runs.
- Integration test: periodic backup is skipped when the per-template lock is
  held.

## Risks

- **Unverified:** whether `colab download` accepts the relative remote path
  form (`content/cm/...`) used by `colab upload`. Verify manually with a real
  session before implementing; if it needs `/content/cm/...`, change
  `USERDATA_REMOTE_REL` usage for downloads only and note it in code.
- Changes since the last periodic backup are lost when the watchdog kills the
  VM. This is accepted and documented in `docs/TEMPLATES.md`.
