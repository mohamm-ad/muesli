# Testing Strategy

## Standard

This repository treats tests as part of the product contract. New capabilities should land with the tests
that prove the behavior, not as follow-up cleanup.

## Required Test Layers

- unit tests for pure logic crates such as `domain`, `config`, `storage`, and `export-markdown`
- golden fixture tests for note/session/transcript and representative IPC envelopes
- contract tests for provider adapters with mocked responses and explicit failure fixtures
- integration tests for end-to-end finalization flows
- snapshot tests when markdown note output changes
- TUI view or interaction tests for configuration and workflow surfaces
- ignored or nightly smoke tests for real platform capture

## Fixture Strategy

- keep canonical transcript and audio fixture names stable under `fixtures/`
- treat `fixtures/contracts/config.example.toml` as the canonical parsed config sample and keep it aligned with `examples/config.example.toml`
- use builder helpers in `crates/test-support` instead of open-coded session construction
- keep snapshot tests narrow and readable so exported note diffs stay useful in review
- prefer deterministic mock providers over live APIs in CI

## CI Matrix

- `ubuntu-latest`: full lint and test pass
- `macos-latest`: lint, tests, and platform-specific compile coverage

## CI Gates

- `cargo fmt --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `lychee --root-dir / README.md docs/*.md`

## Rules For New Providers And Backends

- every provider adapter must add request/response contract tests
- every new export-affecting change must add or update markdown snapshots
- every platform backend must add at least one ignored smoke test and one unit test
- no feature is complete if only the happy path is tested
