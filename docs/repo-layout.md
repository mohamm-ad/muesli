# Repo Layout

## Applications

- `apps/tui`: terminal UI, configuration flows, session visibility
- `apps/daemon`: long-running orchestration process and local IPC endpoint

## Core Crates

- `crates/domain`: meeting/session/transcript/note state and transitions
- `crates/config`: config loading, validation, output path rules, profile references
- `crates/ipc`: daemon/TUI requests and events
- `crates/storage`: artifact paths, session persistence, SQLite index
- `crates/pipeline`: provider-driven orchestration and finalization flow
- `crates/export-markdown`: canonical markdown rendering and regeneration

## Integration Boundaries

- `crates/provider-api`: shared traits and payload contracts
- `crates/provider-openai`: OpenAI defaults and adapter surface
- `crates/provider-deepgram`: Deepgram defaults and adapter surface
- `crates/provider-google`: Google Gemini defaults and adapter surface
- `crates/provider-anthropic`: Anthropic defaults and adapter surface
- `crates/provider-ollama`: Ollama defaults and adapter surface
- `crates/capture-core`: common capture traits and normalization helpers
- `crates/capture-macos`: macOS capture backend
- `crates/capture-linux`: Linux capture backend
- `crates/test-support`: builders, mocks, fixture helpers

## Services

- `services/pyannote-sidecar`: optional JSON-boundary local diarization service

## Contracts And Examples

- `fixtures/contracts`: normative bundle and IPC examples
- `fixtures/contracts/config.example.toml`: canonical config fixture that mirrors the checked-in example file
- `examples/config.example.toml`: parseable sample config for contributors
- `docs/phase-2-handbook.md`: current future-dev source of truth for the artifact-first runtime

## Dependency Constraints

- applications depend on crates; crates do not depend on applications
- `domain` has no filesystem, network, UI, or platform-specific code
- provider crates depend on `provider-api` and `domain`, not on UI crates
- capture crates depend on `capture-core` and `domain`, not on summary providers
- `storage` and `export-markdown` own on-disk formats
- `pipeline` coordinates work but does not define canonical models

## Why This Layout

- it keeps product contracts visible and testable
- it lets providers and capture backends evolve independently
- it prevents the TUI from becoming the place where business logic accumulates
- it leaves room for mobile or alternate frontends later without rewriting the core
