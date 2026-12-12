# SPEC-0001 — Rename Profile → Template

- **Status:** Draft
- **Phase:** 1
- **Depends:** —

## Problem

"Profile" does not communicate that the object is an environment recipe. The
concept is renamed to "Template" across code, CLI, API, UI, database and docs.

## Goals

- Every occurrence of the profile concept is renamed to template.
- Behavior is unchanged. This spec is a pure rename.

## Non-goals

- Changing fields of the model (SPEC-0002).
- Changing the start/stop pipeline (SPEC-0003).

## Design

### Rename table

Apply exactly these renames. Match whole identifiers; preserve case style.

| Old | New |
|---|---|
| `Profile` (struct) | `Template` |
| `ProfileView` | `TemplateView` |
| `ProfileDraft` (cm-web) | `TemplateDraft` |
| `profile_id` (fields, params, variables) | `template_id` |
| `profile` / `profiles` (variables, fns, modules) | `template` / `templates` |
| `crates/cm-core/src/profiles.rs` | `crates/cm-core/src/templates.rs` |
| `crates/cm-web/src/profiles.rs` | `crates/cm-web/src/templates.rs` |
| `AppPaths::profiles_dir` | `AppPaths::templates_dir` = `<config_dir>/templates` |
| `CmError::ProfileNotFound` | `CmError::TemplateNotFound` |
| `CmError::InvalidProfileId` | `CmError::InvalidTemplateId` |
| `validate_profile_id` | `validate_template_id` |
| `start_profile` / `stop_profile` | `start_template` / `stop_template` |
| CLI `cm profile <action>` | `cm template <action>` (no alias for `profile`) |
| CLI positional arg named `profile` | `template` |
| HTTP `/api/v1/profiles[...]` | `/api/v1/templates[...]` |
| UI route and labels "Profile(s)" | "Template(s)" |
| `StatusSnapshot.profiles` | `StatusSnapshot.templates` |

`Template` collides with no existing type in the workspace. If a crate imports
another type named `Template`, rename the import with `as`.

HTTP routes under `/api/v1/sessions/{id}/...` keep their paths; `{id}` is now
documented as the template id.

### Database migration

In `Db::migrate` (`crates/cm-core/src/db.rs`), after the `CREATE TABLE IF NOT
EXISTS` batch:

1. Change the `CREATE TABLE` statements so new databases use `template_id`.
2. For each table in `[sessions, setup_phases, leases, events]`: query
   `PRAGMA table_info(<table>)`. If a column named `profile_id` exists, run
   `ALTER TABLE <table> RENAME COLUMN profile_id TO template_id`.
3. Drop and recreate the indexes whose definitions reference the column:
   - `idx_sessions_profile_state` → `idx_sessions_template_state ON sessions(template_id, state)`
   - `idx_setup_phases_profile` → `idx_setup_phases_template ON setup_phases(template_id, phase)`

   Use `DROP INDEX IF EXISTS` for the old names.

Every SQL statement in `db.rs` that references `profile_id` is updated.

### Files on disk

The old `~/.config/colab-manager/profiles/` directory is ignored. It is not
migrated or deleted.

### Docs

Update `README.md`, `docs/PROJECT.md` and `docs/SKILL.md`: every mention of
profile becomes template, and every `cm profile` command becomes
`cm template`.

## Acceptance

1. `grep -rniE 'profile' crates/ docs/SKILL.md README.md` returns no matches,
   except inside the migration code from step 2–3 above.
2. `cm template list --json` returns the seeded templates.
3. An existing `state.db` with `profile_id` columns opens without error and its
   sessions are listed in `cm status`.
4. A fresh `state.db` has `template_id` columns.

## Test plan

- Existing unit and integration tests pass after renaming.
- New unit test in `db.rs`: create a database with the old schema (`profile_id`
  columns), insert one session, call `migrate`, and assert the row can be read
  through `template_id`.

## Risks

- Topcoat route discovery may depend on module/function names. Run the
  integration tests after renaming the `cm-web` module.
