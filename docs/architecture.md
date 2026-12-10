# Architecture

## Core Model

The repository is organized around a stable split:

- `apps/tui` is the file-first control surface and local daemon client
- `apps/daemon` owns capture orchestration, transcription, bundle creation, summary reruns, and background work
- pure crates model meeting state, provider contracts, storage, and markdown export
- platform and provider crates stay replaceable behind stable interfaces

## Component Responsibilities

- `domain`: pure session, transcript, provider, setup, and preset models
- `config`: on-disk configuration, split setup registries, preset merging, and validation rules
- `ipc`: request/response/event schema between TUI and daemon
- `storage`: artifact layout plus SQLite session index and local app state
- `pipeline`: shared orchestration contracts for future deeper post-call flows
- `export-markdown`: canonical note rendering and managed-section regeneration
- `provider-api`: traits and request/response contracts for external or local AI services
- `capture-core`: helper protocol and shared capture abstractions
- `capture-macos`: helper-driven macOS capture backend descriptor plus helper binary
- `capture-linux`: helper-driven Linux capture backend descriptor plus helper binary

## Setup Model

Phase 4 keeps the split config registries introduced in phase 3:

- `transcription_profiles`
- `summarization_profiles`
- `diarization_profiles`
- `templates`

The daemon composes these into a resolved `ProviderProfile` at session start. Reusable combinations are
stored in `session-presets.toml`, while the machine-local SQLite index stores `last_used_setup`.

Provider choice and note shape stay separate:

- summarization profiles choose where summary generation runs and which model is used
- templates choose the `system_prompt` and `output_instructions` Muesli sends to that provider
- templates still target Muesli's fixed structured summary schema (`summary`, `decisions`, `action_items`)

Selection precedence is:

1. valid last-used setup from SQLite
2. valid `default_session_preset`
3. valid component defaults from `config.toml`
4. recommended local setup for the current host
5. explicit user choice from the dashboard drawers

## Storage Model

The canonical per-session layout is:

```text
<output_root>/YYYY-MM-DD/<slug>/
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

By default, `output_root` points at `~/Documents/Meetings`, so sessions land under that folder
without an extra nested `Meetings/` segment.

`note.md` plus the session artifacts are the user-owned source of truth. SQLite exists only for fast
local lookup, history, and local app state such as the last-used setup.

The persisted bundle is versioned:

- `session.toml` carries `format_version = 4`
- note frontmatter carries `format_version: 4`
- `transcript.jsonl` is versioned by the bundle/session contract rather than by a per-line field
- `session.toml` also records per-step finalization metadata for diarization and summarization

## Live Capture Model

Live capture is helper-driven rather than in-process:

- the daemon launches one helper binary per host platform
- helpers speak newline-delimited JSON over stdio using `capture-core`
- helpers support `probe` preflight and emit `probed`, `ready`, `audio-chunk`, `meter`, `warning`, `error`, and `stopped`
- the daemon owns normalization, source mixing, canonical WAV assembly, checkpointing, and failure handling

The current helper implementations are:

- `macOS`: native Core Audio system-audio taps plus `AVAudioEngine` microphone capture, with per-source artifact recording and offline final WAV rendering
- `Linux`: `parecord` when available, otherwise `ffmpeg -f pulse`, which also works on PipeWire systems exposing a Pulse-compatible server

## Local Transcription Model

Local transcription is direct command execution, not an internal sidecar service:

- the daemon invokes `runtime.command` with optional static `runtime.args`
- `whisper.cpp` profiles get daemon-owned `-m`, `-f`, `-otxt`, and `-of` arguments
- `NeMo`-style profiles get daemon-owned model/audio/output arguments
- the daemon also exports runtime env vars such as:
  - `MUESLI_AUDIO_PATH`
  - `MUESLI_OUTPUT_PREFIX`
  - `MUESLI_MODEL_PATH`
  - `MUESLI_MODE`
  - `MUESLI_WINDOW_START_MS`
  - `MUESLI_WINDOW_END_MS`

Checkpoint runs produce replaceable live transcript rows. Stopping a session triggers a full-pass
transcription over `audio/captured.wav`, then optional post-call diarization, and then summary/export.

Phase 4 diarization backends are:

- `Deepgram` over HTTP
- `LocalSidecar` over a stable JSON stdin/stdout contract

HTTP-backed providers share one retry policy and one credential resolver. Credentials may come from:

- environment variables
- `macOS Keychain` through `security`
- `Linux Secret Service` through `secret-tool`

## IPC Model

Daemon/TUI messages are wrapped in a versioned request/response/event envelope:

- `protocol_version = 4`
- client payloads are `DaemonRequest`
- server payloads are `DaemonResponse` or `DaemonEvent`

The request set now includes:

- `GetStatus`
- `GetSetupOptions`
- `SubscribeEvents`
- `UnsubscribeEvents`
- `ListSessions`
- `GetSession`
- `ImportSession`
- `StartSession`
- `StopSession`
- `RerunSummary`
- `SaveSessionPreset`
- `DeleteSessionPreset`
- `VerifySelection`

The dashboard keeps one command client and one subscription client. Subscriptions are the primary live
update path; `GetStatus` and `GetSession` remain recovery tools.

## Sequence Diagram

```mermaid
sequenceDiagram
    participant T as TUI
    participant D as Daemon
    participant H as Capture Helper
    participant L as Local Runtime
    participant S as Summary Provider
    participant F as Filesystem

    T->>D: StartSession(setup, preset, capture toggles)
    D->>F: create canonical bundle shell
    T->>D: SubscribeEvents()
    D->>H: start_capture(system_audio?, microphone?)
    H-->>D: ready + audio_chunk + meter
    D->>F: update audio/captured.wav
    D->>F: persist checkpoint transcript.jsonl updates
    D->>L: transcribe checkpoint window
    D-->>T: TranscriptDelta + AudioLevel + CheckpointPersisted
    T->>D: StopSession(session_id)
    D->>L: transcribe full audio/captured.wav
    D->>S: diarize final transcript (optional)
    D->>S: summarize final transcript (optional)
    D->>F: write final note.md/session.toml/transcript.jsonl + finalization receipt
    D-->>T: FinalizationProgress + NoteExported + SessionStatusUpdated
```

## Dependency Rules

- provider crates cannot depend on `apps/tui`
- capture crates cannot depend on summarization crates
- `export-markdown` cannot perform network IO
- `domain` stays pure and easy to test
- `pipeline` should avoid owning platform or UI details
