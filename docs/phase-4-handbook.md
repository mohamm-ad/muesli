# Phase 4 Handbook

This handbook is historical. The current implementation guide is
[docs/phase-5-handbook.md](phase-5-handbook.md).

## Goal

Phase 4 hardens the phase-3 desktop slice for real post-call workflows:

- post-call diarization before summary/export
- shared retry and backoff across HTTP-backed providers
- production keychain-backed credential resolution on `macOS` and `Linux`

## User-Facing Commands

- `museli-daemon doctor`
- `museli-daemon --config <path> serve`
- `museli --config <path> doctor`
- `museli --config <path> dashboard`
- `museli --config <path> sessions`
- `museli --config <path> session <uuid>`
- `museli --config <path> import-session ...`
- `museli --config <path> rerun-summary ...`
- `museli --config <path> verify-selection --kind <kind> --selection-id <id>`

## Finalization Model

Phase 4 upgrades the bundle and IPC contracts to `v4`.

The finalization sequence is now:

1. import or full-pass transcription produces the canonical transcript
2. optional post-call diarization runs against retained audio
3. summarization runs against the diarized transcript when available
4. markdown export and finalization receipt are written

The persisted session contract now includes a `finalization` block with per-step outcome:

- `diarization.outcome = pending|applied|skipped|failed`
- `summarization.outcome = pending|applied|skipped|failed`
- each step also records `retries` and optional `detail`

`Diarization` is best-effort:

- if the provider returns usable speaker labels, the transcript is replaced before summary/export
- if audio is unavailable or diarization fails, the original transcript is preserved and export continues
- live speaker labeling is still out of scope; diarization remains post-call only

## Provider And Credential Model

Supported post-call diarization backends:

- `Deepgram` over HTTP
- `LocalSidecar` over a JSON stdin/stdout contract

The local sidecar receives:

- audio path
- seed transcript
- selected model plus runtime hints

and returns:

- speaker-labeled transcript rows
- confidence values on transcript rows
- provenance metadata describing the sidecar result

Credential references now resolve from:

- environment variables
- `macOS Keychain` through `security`
- `Linux Secret Service` through `secret-tool`

`verify-selection` uses the same credential resolver and retry policy as the live providers.

## Bundle And IPC Contract

Phase 4 upgrades the public version tags:

- `session.toml` carries `format_version = 4`
- note frontmatter carries `format_version: 4`
- daemon/TUI envelopes carry `protocol_version = 4`

`FinalizationProgress` now includes:

- `importing`
- `transcribing`
- `diarizing`
- `summarizing`
- `exporting`

## Testing Expectations

Required local checks:

- `cargo fmt --all --check`
- `cargo test --workspace --locked`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `lychee --root-dir / README.md docs/*.md`
- `swift test --package-path crates/capture-macos/swift-helper` on macOS when editing the Core Audio capture helper

Phase-4-specific coverage includes:

- retry policy and secret-store unit tests
- Deepgram diarization contract tests
- local sidecar request/response tests
- daemon finalize-flow tests for diarization success, skip, and failure fallback
- bundle and IPC fixture updates for `v4`
