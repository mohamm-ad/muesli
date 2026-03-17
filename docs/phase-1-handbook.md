# Phase 1 Handbook

## Purpose

Phase 1 is the hardened foundation for `oss-meeting-tui`. It exists to lock contracts, developer
workflow, and test coverage before real capture and provider integrations land in later phases.

## What Phase 1 Includes

- versioned session and note contracts
- versioned daemon/TUI IPC envelopes
- canonical artifact bundle layout
- deterministic mocked pipeline tests
- contributor docs, example config, and contract fixtures

## What Phase 1 Explicitly Defers

- real platform capture implementations
- real BYOK provider HTTP clients
- production keychain integration
- richer start/stop session UX beyond scaffold commands and dashboard rendering

## Repository Map

- `apps/daemon`: doctor-first scaffold for the future background orchestration process
- `apps/tui`: dashboard and CLI scaffold for the future terminal control plane
- `crates/domain`: pure meeting, transcript, provider, and lifecycle contracts
- `crates/config`: configuration parsing, validation, and output-root resolution
- `crates/ipc`: versioned daemon/TUI request and event envelope
- `crates/storage`: bundle path rules, persistence, and SQLite session index
- `crates/export-markdown`: canonical note rendering and managed-section regeneration
- `crates/pipeline`: deterministic finalization orchestration used by integration tests
- `crates/provider-api`: provider traits and shared request/response contracts
- `crates/provider-*`: scaffolded adapters and provider defaults
- `crates/capture-*`: scaffolded platform capture boundaries
- `crates/test-support`: shared builders, fixed fixtures, and mock providers
- `services/pyannote-sidecar`: future optional local diarization boundary

## Core Responsibilities

- `domain` owns the session state machine and transcript merge semantics
- `storage` owns the artifact layout contract and on-disk bundle persistence
- `export-markdown` owns the markdown note contract, including managed sections
- `ipc` owns the local protocol shape; no other crate should invent ad-hoc wire payloads
- `pipeline` composes existing contracts; it should not redefine session or note formats
- application crates remain thin and should not absorb domain or persistence logic

## Canonical Artifact Bundle

```text
Meetings/YYYY/MM/DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
  artifacts/
```

- `session.toml` carries `format_version = 1`
- `note.md` frontmatter carries `format_version: 1`
- `transcript.jsonl` is versioned by the bundle/session contract rather than a per-line field

## IPC Contract

Daemon/TUI JSON is wrapped in an envelope:

```json
{
  "protocol_version": 1,
  "payload": { "...": "..." }
}
```

The payload remains the existing tagged request/event enum shape. Phase 1 does not add migrations;
it adds explicit protocol labeling so later phases can evolve safely.

## Fixture Policy

`fixtures/contracts/` is normative. The checked-in examples are:

- canonical `note.md`
- canonical `session.toml`
- canonical `transcript.jsonl`
- canonical IPC request/event JSON
- canonical `config.example.toml`

If a contract changes intentionally, update the fixture, the matching tests, and the relevant docs in
the same change.

## Test Matrix

- `meeting-domain`: session transitions, failure states, transcript merge ordering and replacement rules
- `meeting-config`: config validation, example-config parsing, and fixture parity
- `meeting-ipc`: request/event round-trips plus canonical JSON envelope fixtures
- `meeting-storage`: bundle layout, JSONL rendering, SQLite indexing, and persisted bundle fixtures
- `meeting-export-markdown`: note rendering, regeneration behavior, empty-state handling, and canonical note fixtures
- `meeting-pipeline`: deterministic finalize integration paths, including unhappy-path provider failures
- `apps/daemon` and `apps/tui`: CLI/help smoke coverage; `apps/tui` also keeps a dashboard render smoke test

## Local Commands

1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test --workspace --locked`
4. `lychee --root-dir / README.md docs/*.md`

## Review Checklist

- does the change keep phase 1 scoped to foundation hardening?
- are the docs, fixtures, and tests aligned with the implementation?
- does a contract change update its golden example?
- are unhappy paths covered, not just the happy path?
- does the change preserve the files-first ownership model rather than pushing logic into app-only state?

## Next Phase Handoff

Phase 2 should build on these contracts, not redefine them casually. The expected next work is:

- richer daemon/TUI local workflow
- session history and rerun UX
- deeper fixture coverage where phase-2 behavior expands public surface
- real capture, real provider adapters, and secret-store integration after the contracts remain stable
