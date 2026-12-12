# Implementation specs — Templates

Design: [../TEMPLATES.md](../TEMPLATES.md).

Implement in this order. Each spec must pass `cargo build --workspace`,
`cargo test --workspace` and `cargo clippy --workspace -- -D warnings` before
the next one starts.

| Spec | Title | Depends on |
|---|---|---|
| [SPEC-0001](SPEC-0001-rename-profile-to-template.md) | Rename Profile → Template | — |
| [SPEC-0002](SPEC-0002-template-directory-format.md) | Template directory format | 0001 |
| [SPEC-0003](SPEC-0003-start-pipeline.md) | Start pipeline: install, restore, start | 0002 |
| [SPEC-0004](SPEC-0004-user-folder-backup.md) | User folder backup and restore | 0003 |
| [SPEC-0005](SPEC-0005-artifact-pull.md) | Artifact pull (`cm pull`) | 0004 |
| [SPEC-0006](SPEC-0006-secrets.md) | Secrets | 0003 |
| [SPEC-0007](SPEC-0007-monthly-budget.md) | Monthly budget limit | 0001 |
| [SPEC-0008](SPEC-0008-session-loss-recovery.md) | Session loss detection and recovery | 0004 |
| [SPEC-0009](SPEC-0009-llama-swap-integration.md) | llama-swap integration (`cm attach`) | 0001 |

SPEC-0006 to 0009 are independent of each other and can be implemented in any
order once their dependency is done.

## Global rules

- The project is pre-release. No backward compatibility is required for YAML
  files, CLI flags or HTTP routes unless a spec says otherwise.
- Do not add attribution lines to code, commits or docs.
- All user-facing strings (UI, CLI help) are in English.
- Every new `ColabClient` trait method must also be implemented by the mock
  client used in `crates/cm-web/tests/integration.rs`.
