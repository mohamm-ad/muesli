# Contributing

## Baseline

- keep the repository aligned with the current phase-5 desktop scope
- preserve the file-first ownership model and the versioned bundle / IPC contracts
- treat `fixtures/contracts/` as normative contract examples

## Branch And Change Shape

- prefer short-lived topic branches; use a clear prefix such as `codex/<topic>` when creating a new branch
- keep changes small enough that contract, fixture, and doc updates can be reviewed together
- if a change crosses crates, document the dependency reason in the PR description

## Before Opening A PR

1. Run `cargo fmt --all --check`.
2. Run `cargo clippy --workspace --all-targets -- -D warnings`.
3. Run `cargo test --workspace --locked`.
4. If you changed packaging or onboarding flows, run `scripts/build-release-archive.sh dist`.
5. If you built a release archive locally, run `scripts/smoke-release-archive.sh dist/<archive>.tar.gz`.
6. Read `docs/phase-5-handbook.md` if your change touches docs, onboarding, release packaging, or public contracts.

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
- do not let release packaging, setup, or doctor behavior drift from the documented archive and readiness model
