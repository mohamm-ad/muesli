# Testing Strategy

## Standard

This repository treats tests as part of the product contract. New capabilities should land with the tests
that prove the behavior, not as follow-up cleanup.

## Required Test Layers

- unit tests for pure logic crates such as `domain`, `config`, `storage`, and `export-markdown`
- golden fixture tests for note/session/transcript and representative IPC envelopes
- contract tests for provider adapters with mocked responses and explicit failure fixtures across `OpenAI`, `Google`, `Anthropic`, `Deepgram`, and `Ollama`
- helper protocol tests for `capture-core`
- integration tests that run a fake capture helper plus a fake transcription CLI through the daemon live-session flow
- snapshot or render tests for dashboard layout and drawer states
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

## CI Gates

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `lychee --root-dir / README.md docs/*.md`

## Manual Host Smoke Checklist

### macOS

- `meeting-tui ... doctor` shows the expected config and managed presets paths
- `meeting-tui ... doctor` reports the ScreenCaptureKit helper, support floor, and capture permission states
- `verify-selection` succeeds for the chosen local transcription profile
- the first live run can request `Screen Recording` and `Microphone` access
- microphone capture works with the default device or the configured `OSS_MEETING_TUI_MACOS_MIC_DEVICE_ID`
- system audio capture works without a loopback device
- both capture sources enabled together produce live transcript updates and moving meters
- stop/finalize writes `audio/captured.wav`, `transcript.jsonl`, `note.md`, and a finalization receipt

### Linux

- `meeting-tui ... doctor` shows the expected config and managed presets paths
- `verify-selection` succeeds for the chosen local transcription profile
- microphone capture works from the configured source
- system audio capture works from the configured Pulse/PipeWire monitor source
- both capture sources enabled together produce live transcript updates and moving meters
- stop/finalize writes `audio/captured.wav`, `transcript.jsonl`, `note.md`, and a finalization receipt

## Rules For New Providers And Backends

- every provider adapter must add request/response contract tests
- every new export-affecting change must add or update markdown snapshots
- every platform backend must add at least one protocol/unit test and one ignored/manual smoke path
- no feature is complete if only the happy path is tested
