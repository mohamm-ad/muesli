# Testing Strategy

## Standard

This repository treats tests as part of the product contract. New capabilities should land with the tests
that prove the behavior, not as follow-up cleanup.

## Required Test Layers

- unit tests for pure logic crates such as `domain`, `config`, `storage`, and `export-markdown`
- golden fixture tests for note/session/transcript and representative IPC envelopes
- contract tests for provider adapters with mocked responses and explicit failure fixtures across `OpenAI`, `Google`, `Anthropic`, `Deepgram`, and `Ollama`
- unit tests for provider retry classification, retry delays, and secret-store credential resolution
- contract tests for the `LocalSidecar` diarization adapter, including malformed JSON and non-zero exit handling
- helper protocol tests for `capture-core`
- integration tests that run a fake capture helper plus a fake transcription CLI through the daemon live-session flow
- snapshot or render tests for dashboard layout and drawer states
- CLI tests for `setup --help`, missing-config readiness, and readiness-oriented `doctor`
- archive smoke coverage for the packaged `bin/` layout
- ignored/manual host smoke tests for real `macOS` and `Linux` capture

## Fixture Strategy

- keep canonical transcript and audio fixture names stable under `fixtures/`
- treat `fixtures/contracts/config.example.toml` as the canonical parsed config sample and keep it aligned with `examples/config.example.toml`
- keep representative IPC examples for import, start, status, and subscription flows under `fixtures/contracts/ipc`
- use builder helpers and the mock HTTP server in `crates/test-support` instead of open-coded session construction
- prefer deterministic fake helpers and fake transcription commands over live audio devices in CI

## CI Matrix

- `ubuntu-latest`: full lint and test pass
- `macos-latest`: lint, tests, and helper-binary compile coverage
- separate release archive workflow: `ubuntu-latest` and `macos-14`

## CI Gates

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `lychee --root-dir / README.md docs/*.md`
- release archive workflow runs `scripts/build-release-archive.sh` plus `scripts/smoke-release-archive.sh`

## Manual Host Smoke Checklist

### macOS

- `muesli setup` can write a starter config and optional default preset
- `muesli ... doctor` shows the expected config and managed presets paths
- `muesli ... doctor` reports readiness as `READY`, `WARN`, or `BLOCKED`
- `muesli ... doctor` reports the macOS Core Audio helper, support floor, and system-audio/microphone permission states
- `verify-selection` succeeds for the chosen local transcription profile and any selected keychain-backed cloud profile
- the first live run can request `Screen Recording` and `Microphone` access
- microphone capture works with the default device or the configured `MUESLI_MACOS_MIC_DEVICE_ID`
- system audio capture works without a loopback device
- both capture sources enabled together produce live transcript updates and moving meters
- stop/finalize writes `audio/captured.wav`, `transcript.jsonl`, `note.md`, and a finalization receipt
- post-call diarization succeeds for `Deepgram` or `LocalSidecar` when configured and retained audio is available

### Linux

- `muesli setup` can write a starter config and optional default preset
- `muesli ... doctor` shows the expected config and managed presets paths
- `muesli ... doctor` reports readiness as `READY`, `WARN`, or `BLOCKED`
- `verify-selection` succeeds for the chosen local transcription profile and any selected keychain-backed cloud profile
- microphone capture works from the configured source
- system audio capture works from the configured Pulse/PipeWire monitor source
- both capture sources enabled together produce live transcript updates and moving meters
- stop/finalize writes `audio/captured.wav`, `transcript.jsonl`, `note.md`, and a finalization receipt
- post-call diarization succeeds for `Deepgram` or `LocalSidecar` when configured and retained audio is available

## Rules For New Providers And Backends

- every provider adapter must add request/response contract tests
- every HTTP-backed provider must cover retryable `408`, `429`, or `5xx` behavior explicitly
- every new export-affecting change must add or update markdown snapshots
- every platform backend must add at least one protocol/unit test and one ignored/manual smoke path
- no feature is complete if only the happy path is tested
