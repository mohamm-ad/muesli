# Contributing

## Baseline

- keep phase 1 scoped to foundation hardening
- do not land real capture backends or real provider HTTP adapters in phase 1 changes
- treat `fixtures/contracts/` as normative contract examples

## Branch And Change Shape

- prefer short-lived topic branches; use a clear prefix such as `codex/<topic>` when creating a new branch
- keep changes small enough that contract, fixture, and doc updates can be reviewed together
- if a change crosses crates, document the dependency reason in the PR description

## Before Opening A PR

1. Run `cargo fmt --all --check`.
2. Run `cargo clippy --workspace --all-targets -- -D warnings`.
3. Run `cargo test --workspace --locked`.
4. Read `docs/phase-1-handbook.md` if your change touches contracts, fixtures, or docs.

## Contract Changes

- if you change `session.toml`, `note.md`, `transcript.jsonl`, or IPC JSON, update:
  - the code
  - the matching fixture under `fixtures/contracts/`
  - the tests that assert the fixture
  - the handbook and any affected docs
- breaking a golden fixture without updating docs and tests in the same PR is not acceptable

## Review Expectations

- prefer small, explicit changes over broad rewrites
- add tests for both happy and unhappy paths
- keep user-facing docs and contributor docs aligned with the actual implementation
- avoid pushing phase-2 behavior into phase 1 under the label of “cleanup”
