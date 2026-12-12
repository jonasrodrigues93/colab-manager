# SPEC-0003 — Start pipeline: install, restore, start

- **Status:** Draft
- **Phase:** 3
- **Depends:** SPEC-0002

## Problem

The start pipeline runs one setup script under the generic 180 s command
timeout, cannot tell whether the script failed, and has a "model download"
phase that does nothing.

## Goals

- Run `install.sh` with the template's own timeout, then (placeholder for)
  restore, then `start.sh`, then the existing tunnel/bridge/health step.
- Detect script failure reliably.
- Phases match the real steps.

## Non-goals

- Restore logic itself (SPEC-0004). This spec only reserves the phase.

## Design

### Phases (`SetupPhase` in `models.rs`)

| Index | Variant | `as_str` | `label` |
|---|---|---|---|
| 0 | `Allocation` | `allocation` | Finding a machine |
| 1 | `Install` | `install` | Installing |
| 2 | `Restore` | `restore` | Restoring your files |
| 3 | `HealthCheck` | `health_check` | Starting the service |

`SetupPhase::parse` also accepts the legacy strings `setup_script` → `Install`
and `model_download` → `Restore`, so old rows in `setup_phases` stay readable.

### Script execution with timeout and exit status

Add to the `ColabClient` trait:

```rust
fn exec_bash_timeout<'a>(
    &'a self,
    session_name: &'a str,
    script: &'a str,
    timeout: Duration,
) -> BoxFuture<'a, Result<String>>;
```

`CliColabClient` implements it with the same logic as `exec_bash`, but uses the
given timeout instead of `cmd_timeout`. Refactor `run_colab` to take the
timeout as a parameter; existing callers pass `self.cmd_timeout`.

New function in `cm-web` (manager module):

```rust
async fn run_script(&self, session: &str, name: &str, body: &str, timeout: Duration) -> Result<()>
```

1. Upload is not used. The script body is wrapped and sent through
   `exec_bash_timeout`:

   ```bash
   cat > /content/cm/<name>.sh <<'__CM_EOF__'
   <body>
   __CM_EOF__
   chmod +x /content/cm/<name>.sh
   set +e
   /content/cm/<name>.sh > /content/cm/<name>.log 2>&1
   echo "__CM_EXIT=$?"
   tail -n 50 /content/cm/<name>.log
   ```

   If `body` contains a line equal to `__CM_EOF__`, return
   `CmError::Validation` without running anything.
2. Parse the output. Find the line matching `^__CM_EXIT=(\d+)$`.
   - Missing line → error `"<name> produced no exit status"`.
   - Code ≠ 0 → error `"<name> exited with code <n>"`.
3. Append every output line after the marker to the template log via
   `append_log`, prefixed with `<name>: `.

`<name>` is `install` or `start`.

### Pipeline (`run_setup_pipeline` in `manager.rs`)

Replace phase 1 and phase 2 with:

1. **Allocation** (unchanged): create the VM, then bootstrap the watchdog.
   Watchdog failure fails the session (unchanged).
2. **Install:** if `install.sh` exists, `run_script(..., "install", body,
   Duration::from_secs(template.install_timeout_secs))`. Error → `fail_session`
   with the error text. Missing file → log `"no install.sh; skipping"`.
3. **Restore:** call `self.restore_user_folders(&template, &session)`, which in
   this spec is a stub that returns `Ok(())` and logs nothing. Record the phase
   duration only when `template.user_folders` is non-empty.
4. **HealthCheck:** if `start.sh` exists, `run_script(..., "start", body,
   Duration::from_secs(120))`. Error → `fail_session`. Then run the existing
   tunnel, bridge and health check code unchanged.

Remove the `on_ready` and `pre_stop` hook execution (fields no longer exist).

### `start.sh` contract (document in `docs/SKILL.md`)

- Must start the service in the background (`nohup <cmd> > /content/cm/service.log 2>&1 &`)
  and return within 120 s.
- Must not wait for the service to be healthy; the manager polls `contract.health`.

### `install.sh` contract (document in `docs/SKILL.md`)

- Runs on a fresh VM on every start, as root, with `/content` as a writable
  area.
- Must finish within `install_timeout_secs`.
- Must exit non-zero on failure (`set -euo pipefail` recommended).

## Acceptance

1. A template whose `install.sh` is `exit 3` ends in state `failed` with
   `error_message` containing `install exited with code 3`.
2. A template whose `install.sh` sleeps 200 s and has
   `install_timeout_secs: 300` succeeds (no 180 s timeout).
3. The last 50 lines of `install.sh` output appear in `cm logs <id>`.
4. `cm status <id> --json` shows phases `allocation`, `install`, `restore`,
   `health_check` in order during startup.

## Test plan

- Unit test for the exit-marker parser: success, non-zero, missing marker.
- Unit test: body containing `__CM_EOF__` is rejected.
- Integration test with the mock client: the mock's `exec_bash_timeout` returns
  output with `__CM_EXIT=1`; assert the session fails.
- Unit test: `SetupPhase::parse("setup_script") == Some(Install)`.

## Risks

- The exact output format of `colab exec` for `%%bash` cells (extra prefix
  lines, ANSI codes) is not known. The parser must search for the marker line
  anywhere in the output, after stripping ANSI escape sequences and trailing
  `\r`.
