# Phase 3 Handbook

This handbook is historical. The current implementation guide is
[docs/phase-4-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-4-handbook.md).

## Goal

Phase 3 completes the first real end-to-end local desktop product slice:

- helper-driven live capture on `macOS` and `Linux`
- local transcription through direct CLI invocation
- a push-driven dashboard with hotkeys, meters, and live transcript updates
- mix-and-match setup selection with reusable presets and last-used persistence

## User-Facing Commands

- `meeting-daemon doctor`
- `meeting-daemon --config <path> serve`
- `meeting-tui --config <path> doctor`
- `meeting-tui --config <path> dashboard`
- `meeting-tui --config <path> sessions`
- `meeting-tui --config <path> session <uuid>`
- `meeting-tui --config <path> import-session ...`
- `meeting-tui --config <path> rerun-summary ...`
- `meeting-tui --config <path> verify-selection --kind <kind> --selection-id <id>`

## Session Setup Model

The user-authored config now defines separate registries:

- `transcription_profiles`
- `summarization_profiles`
- `diarization_profiles`
- `templates`

The dashboard composes these into a `SessionSetup`. Reusable combinations live in `session-presets.toml`.
The last-used setup is stored in the local SQLite index so repeated sessions start quickly.

## Dashboard Hotkeys

- `r`: start or stop the current live session
- `p`: open the presets/setup drawer
- `t`: transcription picker
- `s`: summarization picker
- `d`: diarization picker
- `m`: template picker
- `h`: session history
- `l`: return to the live dashboard
- `/`: search/filter
- `?`: shortcuts overlay
- `Esc`: close drawer/back
- `Enter`: confirm the highlighted selection
- `Space`: toggle the selected capture source inside the presets drawer

## Live Capture Flow

1. The dashboard sends `StartSession`.
2. The daemon probes capture readiness, creates the canonical bundle shell, and saves the last-used setup.
3. The dashboard opens a subscription channel with `SubscribeEvents`.
4. The daemon launches the platform helper and sends `start_capture`.
5. The helper emits `audio-chunk` and `meter` events.
6. The daemon assembles `audio/captured.wav`, writes checkpoint windows, runs the selected local transcription command, and emits `TranscriptDelta`, `AudioLevel`, and `CheckpointPersisted`.
7. `StopSession` triggers one full-pass transcription over `audio/captured.wav`, optional summarization, and final note export.

## Canonical Bundle

Every live or imported session persists under:

```text
Meetings/YYYY/MM/DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
    captured.wav
  artifacts/
    live/
      checkpoints/
    imports/
    finalizations/
```

Bundle invariants:

- `session.toml` is the versioned session contract with `format_version = 3`
- `note.md` is the user-facing source artifact
- `transcript.jsonl` is the canonical transcript used for reruns
- `audio/captured.wav` is the retained live audio source
- checkpoint WAVs are only kept when `retain_debug_artifacts = true`

## Local Runtime Contract

Transcription profiles may define:

- `runtime.command`
- `runtime.args`
- `runtime.model_path`
- `runtime.device`

The daemon sets helper env vars for local runtimes:

- `OSS_MEETING_TUI_PROVIDER`
- `OSS_MEETING_TUI_MODEL`
- `OSS_MEETING_TUI_AUDIO_PATH`
- `OSS_MEETING_TUI_OUTPUT_PREFIX`
- `OSS_MEETING_TUI_MODEL_PATH`
- `OSS_MEETING_TUI_DEVICE`
- `OSS_MEETING_TUI_MODE`
- `OSS_MEETING_TUI_WINDOW_START_MS`
- `OSS_MEETING_TUI_WINDOW_END_MS`

`whisper.cpp` profiles also receive daemon-owned `-m`, `-f`, `-otxt`, and `-of` arguments.

## Helper Configuration

The capture helper can be overridden with `OSS_MEETING_TUI_CAPTURE_HELPER`.

### macOS

- implementation: native `ScreenCaptureKit`
- support floor: `macOS 26+`
- no loopback device is required for system audio capture
- first run may prompt for `Screen Recording` and `Microphone`
- optional microphone device override: `OSS_MEETING_TUI_MACOS_MIC_DEVICE_ID`

### Linux

- microphone source: `OSS_MEETING_TUI_LINUX_MIC_SOURCE`
- system audio source: `OSS_MEETING_TUI_LINUX_SYSTEM_SOURCE`
- implementation: `parecord` when available, otherwise `ffmpeg -f pulse`

## Testing Expectations

Required local checks:

- `cargo fmt --all --check`
- `cargo test --workspace --locked`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `lychee --root-dir / README.md docs/*.md`
- `swift test --package-path crates/capture-macos/swift-helper` on macOS when editing the ScreenCaptureKit helper

Phase-3-specific test coverage includes:

- helper protocol round-trips in `capture-core`
- backend descriptor/probe coverage in `capture-macos` and `capture-linux`
- daemon live-session tests using a fake helper and fake transcription CLI
- dashboard render tests
- bundle/config/IPC fixture stability
