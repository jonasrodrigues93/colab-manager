# SPEC-0008 — Session loss detection and recovery

- **Status:** Draft
- **Phase:** 8
- **Depends:** SPEC-0004

## Problem

Colab can end a VM on its own (maximum session length, preemption). The
manager detects it in `reconcile_sessions` and marks the session `stopped`
with reason "Ended remotely on Colab", but:

- agents cannot tell this apart from a normal stop;
- nothing restarts the template, even for long-running services where that is
  the expected behavior.

## Goals

- A distinct, machine-readable "lost" outcome.
- Optional automatic recreation per template, bounded so it cannot loop and
  burn credits.

## Non-goals

- Resuming in-flight work on the VM. A recreated VM starts from the recipe plus
  the last user-folder backup.
- Proactive restarts before Colab's maximum session length.

## Design

### Lost outcome

- Add `SessionState::Lost` (serialized `lost`). It is a terminal state like
  `Stopped` and `Failed`; `is_running_or_ready()` returns false.
- `reconcile_sessions` sets `Lost` instead of `Stopped` for vanished sessions
  that were in `Setup`, `Ready` or `Idle`, keeps the same `stop_reason`, and
  records an `EventKind::Err` event `"<name> was ended by Colab"`.
- All code matching on terminal states (`active_sessions` query, history, UI
  badges, CLI exit codes for `wait-ready`) treats `Lost` like `Stopped`.
  `cm wait-ready` returns the runtime error exit code with the message
  `"session lost: ended by Colab"`.

### Template field

```rust
#[serde(default)]
pub on_lost: OnLost,          // notify (default) | recreate

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnLost { #[default] Notify, Recreate }
```

### Recreate

After `reconcile_sessions` marks a session `Lost` and `template.on_lost ==
Recreate`:

1. Count `Lost` sessions of this template with `stopped_at` in the last 60
   minutes. If ≥ 2 (including the current one), do not recreate. Record an
   event `"<name> was lost twice within an hour; not recreating"` and stop.
2. Otherwise call `start_template(template_id, initiator = "recovery",
   lease_owner = None, no_restore = false)`. Budget checks apply normally; a
   `BudgetBlocked` error is recorded as an event and not retried.
3. Leases held on the lost session are not transferred; their owners must
   acquire new ones.

### Visibility

- `cm status <id> --json` includes `last_outcome`: `"stopped" | "failed" |
  "lost"` and `last_stop_reason` from the most recent finished session.
- The UI history marks lost sessions with the label "Ended by Colab".

### Docs

`docs/SKILL.md`: agents must handle `lost` (re-run `cm up` if needed) and must
not assume work in progress survives.

## Acceptance

1. With the mock client, removing a `Ready` session from `list_sessions`
   produces state `lost` after one reconcile pass.
2. With `on_lost: recreate`, a new session for the template starts with
   initiator `recovery`.
3. A third loss within 60 minutes does not start a new session and records
   the "lost twice" event.
4. `cm wait-ready` on a session that becomes lost exits with the runtime error
   code.

## Test plan

- Integration tests with the mock client for acceptance 1–3.
- Unit test: `SessionState::Lost` is not counted as active.

## Risks

- A short Colab API outage could make `list_sessions` omit a live session and
  trigger a false loss. Mitigation: `reconcile_sessions` must only mark a
  session lost when `list_sessions` succeeded **and** returned at least one
  assignment or the keepalive to that session also failed in the last check.
