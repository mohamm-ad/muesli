# Product Requirements Document

## Summary

`Museli` is an open source, local-first meeting capture tool for people who want plain files
instead of a closed note silo. The core user promise is: `your meeting notes are files first, app second`.

The phase-5 product slice is a desktop-focused system for:

- capturing meeting audio from app-agnostic desktop sources
- transcribing locally through user-selected runtimes
- applying post-call speaker diarization through cloud or local sidecars
- generating markdown summaries with mix-and-match local or cloud summary backends
- storing all meeting artifacts in folders the user already controls

## Problem

Tools like Granola are useful, but the output is mediated by the application itself. Users cannot fully
embed those notes into Git repositories, Obsidian vaults, custom automations, or long-term plain-file
archives without going through the vendor interface.

The wedge for this product is direct ownership:

- the note is a markdown file on disk
- the transcript is a line-oriented artifact on disk
- the session metadata is portable
- the SQLite database is only an index and app-state cache, not the source of truth

## Primary Workflows

1. Launch the dashboard and let it connect to or auto-start the local daemon.
2. Start a live capture with the current session setup using `r`.
3. Change transcription, summarization, diarization, template, or capture-source toggles with drawers and hotkeys before the next session.
4. Watch a live transcript, audio meters, and checkpoint status update through push events.
5. Stop the session and finalize the canonical bundle from the final full-pass transcript.
6. Save reusable presets and rely on the last-used setup for repeat sessions.
7. Import an existing transcript and optional audio, or rerun summarization on stored sessions.

## Current Implemented Scope

- `macOS + Linux` desktop support
- background daemon plus `ratatui` dashboard
- dedicated setup wizard plus readiness-oriented doctor output
- helper-driven live capture
- local transcription through direct CLI invocation
- transcript import for `jsonl`, `srt`, and `vtt`
- optional copied audio attachment for provenance
- session history and detail views backed by canonical bundles plus SQLite indexing
- split transcription/summarization/diarization/template selection
- reusable session presets plus last-used setup persistence
- BYOK verification for `OpenAI`, `Google`, `Deepgram`, `Anthropic`, and `Ollama`
- OS keychain-backed credential lookup on supported `macOS` and `Linux` hosts
- transcript-based summarization for `OpenAI`, `Google`, `Anthropic`, and `Ollama`
- post-call diarization for `Deepgram` and `LocalSidecar`
- shared retry/backoff handling across HTTP-backed providers
- markdown output with deterministic regeneration markers
- local SQLite metadata index and app-state cache
- explicit phase-4 contract fixtures and versioned bundle/protocol tags
- release archive packaging for `macOS arm64` and `Linux x86_64`
- packaged smoke coverage for the co-located `bin/` layout

## Deferred Scope

- live speaker labeling during active capture
- interrupted-recording resume across daemon restarts
- native package-manager installers
- signed / notarized macOS distribution

## Explicit Non-Goals

- Windows in v1
- browser UI
- cloud sync
- mobile apps
- calendar bots or meeting bot participation
- collaborative editing

## Permissions And Privacy Model

- meeting artifacts are written to a user-selected folder
- API keys are referenced through OS keychain or environment variables
- repo-tracked config files never contain raw API keys
- users may enable retained raw audio, provider payload traces, and debug artifacts explicitly
- local storage is the default; network use only occurs when the user selects a cloud provider

## Success Criteria

- users can open a meeting note in any markdown editor with no product lock-in
- a live session can be finalized from retained audio without any hosted backend requirement
- managed markdown sections can be regenerated without overwriting user-owned sections
- users can mix local transcription with a different summarization backend
- repeated sessions start quickly because the dashboard restores the last-used setup

## Acceptance Criteria

- `apps/tui` and `apps/daemon` compile in the workspace
- domain/config/storage/export/provider/capture contracts are documented and covered by tests
- phase-4 bundle and IPC fixtures exist for representative live and import flows
- markdown export includes frontmatter plus `Summary`, `Decisions`, `Action Items`, and `Transcript`
- markdown and session contracts expose explicit version fields
- artifact layout matches `<output_root>/YYYY-MM-DD/<slug>/...`
- live sessions produce checkpoint transcript updates before stop/finalize
- stop/finalize replaces live partial transcript rows with the final full-pass transcript and may apply post-call diarization before note export
- imported sessions can still be summarized or re-summarized from stored `transcript.jsonl`
- the daemon supports `GetSetupOptions`, `SubscribeEvents`, `StartSession`, `StopSession`, preset CRUD, import, rerun, and verification
