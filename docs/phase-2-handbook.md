# Phase 2 Handbook

## Status

Phase 2 is complete and historical.

The current implementation guide is [docs/phase-4-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-4-handbook.md).

## What Phase 2 Shipped

Phase 2 delivered the artifact-first desktop slice that phase 3 built on top of:

- a real local daemon boundary
- a TUI client that auto-started the daemon when needed
- transcript-first session import with optional copied audio
- session history and session detail views backed by canonical bundles plus a SQLite index
- real BYOK verification and transcript-based summary reruns

## What Stayed Deferred In Phase 2

- live desktop audio capture
- live transcript streaming
- transcription from captured audio
- richer dashboard interactions
- production keychain integration

## Historical Commands

- `meeting-daemon doctor`
- `meeting-daemon --config <path> serve`
- `meeting-tui --config <path> doctor`
- `meeting-tui --config <path> dashboard`
- `meeting-tui --config <path> sessions`
- `meeting-tui --config <path> session <uuid>`
- `meeting-tui --config <path> import-session ...`
- `meeting-tui --config <path> rerun-summary ...`
- `meeting-tui --config <path> verify-selection ...`

## Why It Matters

Phase 2 established the canonical bundle contract, markdown regeneration rules, and local indexing model
that phase 3 now reuses for live capture and local transcription.
