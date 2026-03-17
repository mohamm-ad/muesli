# Phase 2 Handbook

## Goal

Phase 2 turns the phase-1 foundation into a usable local app without waiting for live capture.
The implemented product slice is:

- a real local daemon boundary
- a TUI client that auto-starts the daemon when needed
- transcript-first session import with optional copied audio
- session history and session detail views backed by canonical bundles plus a SQLite index
- real BYOK profile verification and transcript-based summary reruns

## Non-Goals

Phase 2 does not implement:

- live desktop audio capture
- live transcript streaming
- transcription from imported audio
- diarization from imported audio
- TUI-based config editing
- production keychain integration

## User-Facing Commands

- `meeting-daemon doctor`
- `meeting-daemon --config <path> serve`
- `meeting-tui --config <path> doctor`
- `meeting-tui --config <path> dashboard`
- `meeting-tui --config <path> sessions`
- `meeting-tui --config <path> session <uuid>`
- `meeting-tui --config <path> import-session ...`
- `meeting-tui --config <path> rerun-summary ...`
- `meeting-tui --config <path> verify-profile ...`

The TUI is intentionally file-first in phase 2. Profiles and templates remain authored in TOML. The TUI
loads, selects, and verifies them, but does not edit them.

## Canonical Bundle

Every imported or rerun-capable session persists under:

```text
Meetings/YYYY/MM/DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
    <optional copied audio>
  artifacts/
    imports/
      <original imported transcript when source was not canonical jsonl>
    finalizations/
      <timestamp>.json
```

Bundle invariants:

- `session.toml` is the versioned session contract
- `note.md` is the user-facing source artifact
- `transcript.jsonl` is the canonical transcript used for reruns
- original source files are copied into the bundle; the daemon never mutates the originals
- SQLite is only an index/cache for app UX

## Session Sources

`MeetingSession.source` distinguishes:

- `live-capture`
- `imported-transcript`
- `imported-transcript-with-audio`

Imported sessions also persist `ImportMetadata`:

- transcript format: `jsonl`, `srt`, or `vtt`
- original imported transcript filename
- original imported audio filename when present

## Provider Support

Phase 2 provider behavior:

- verification: `OpenAI`, `Google`, `Anthropic`, `Deepgram`, `Ollama`
- summarization: `OpenAI`, `Google`, `Anthropic`, `Ollama`
- transcription and diarization adapters remain deferred at the daemon/runtime layer

Unsupported summarization providers do not block import. The daemon still creates a transcript-first note
with empty summary content and explicit placeholder managed sections.

## IPC Contract

The phase-2 daemon/TUI protocol uses `protocol_version = 2`.

Requests:

- `GetStatus`
- `ListSessions`
- `GetSession`
- `ImportSession`
- `RerunSummary`
- `VerifyProfile`

Responses:

- daemon status
- session list
- session detail
- import result
- rerun result
- profile verification result
- explicit error payload

Events:

- session status updates
- finalization progress
- profile verification results
- note export completion
- failures

Canonical fixtures live under [fixtures/contracts](/Users/mohammad/Hacking/oss-meeting-tui/fixtures/contracts).

## Import And Rerun Flow

Import:

1. Parse `jsonl`, `srt`, or `vtt`.
2. Normalize into canonical `transcript.jsonl`.
3. Copy original inputs into the bundle.
4. Create `session.toml`.
5. Optionally summarize from the stored transcript.
6. Render `note.md`.
7. Update the SQLite index and emit progress events.

Rerun:

1. Load the stored bundle from disk.
2. Summarize the stored `transcript.jsonl`.
3. Regenerate only managed markdown sections.
4. Write a finalization receipt under `artifacts/finalizations/`.
5. Update the session index row and emit progress events.

## Testing Expectations

Required local checks:

- `cargo fmt --all --check`
- `cargo test --workspace --locked`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `lychee --root-dir / README.md docs/*.md`

Phase-2-specific test coverage now includes:

- transcript import parsing for `jsonl`, `srt`, and `vtt`
- v2 bundle and IPC fixture stability
- provider adapter HTTP contract tests with mocked servers
- daemon import tests for transcript-only and transcript-plus-audio flows
- markdown regeneration safety
- TUI auto-start helper coverage and view rendering smoke tests

## Deferred Work

The next major phase should focus on live capture:

- macOS and Linux system-audio capture
- real transcription from captured audio
- stronger post-call diarization
- richer interactive TUI workflows
- production secret-store support and packaging
