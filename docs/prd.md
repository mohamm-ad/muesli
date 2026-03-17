# Product Requirements Document

## Summary

`oss-meeting-tui` is an open source, local-first meeting capture tool for people who want plain files
instead of a closed note silo. The core user promise is: `your meeting notes are files first, app second`.

The long-term v1 product is a desktop-focused system for:

- capturing meeting audio from app-agnostic desktop sources
- transcribing and finalizing notes with post-call diarization
- generating markdown summaries with BYOK or local AI backends
- storing all meeting artifacts in folders the user already controls

The repository currently implements the phase-2 product slice:

- import an existing transcript and optional source audio into a canonical local bundle
- verify BYOK profiles from the TUI
- summarize or re-summarize the stored transcript into deterministic markdown
- browse local session history and bundle details without a hosted backend

## Problem

Tools like Granola are useful, but the output is mediated by the application itself. Users cannot fully
embed those notes into Git repositories, Obsidian vaults, custom automations, or long-term plain-file
archives without going through the vendor interface.

The wedge for this product is direct ownership:

- the note is a markdown file on disk
- the transcript is a line-oriented artifact on disk
- the session metadata is portable
- the SQLite database is only an index, not the source of truth

## Personas

- power users who organize work in plain files
- engineers who want notes under version control or custom scripts
- founders who need lightweight, private, searchable meeting records
- researchers who want reusable transcripts and summaries
- operators who want BYOK provider control instead of a bundled SaaS stack

## Primary Workflows

1. Launch the TUI and let it connect to or auto-start the local daemon.
2. Import a transcript from `jsonl`, `srt`, or `vtt`, and optionally attach copied source audio.
3. Select a provider profile and summary template from the file-authored config.
4. Write `note.md`, `session.toml`, `transcript.jsonl`, copied imports, and finalization receipts into a canonical bundle.
5. Re-run summarization with a different template or provider profile without losing user edits outside
   managed markdown sections.
6. Review session history and bundle details directly from local artifacts.

Live desktop capture remains a later workflow and is explicitly deferred beyond the current phase-2 slice.

## Current Implemented Scope

- `macOS + Linux` desktop support
- background daemon plus `ratatui` control plane
- hybrid local-first mode
- transcript import for `jsonl`, `srt`, and `vtt`
- optional copied audio attachment for provenance
- session history and detail views backed by canonical bundles plus SQLite indexing
- BYOK verification for `OpenAI`, `Google`, `Deepgram`, `Anthropic`, and `Ollama`
- transcript-based summarization for `OpenAI`, `Google`, `Anthropic`, and `Ollama`
- markdown output with deterministic regeneration markers
- local SQLite metadata index
- API key verification and key-reference storage model
- explicit phase-2 contract fixtures and lightweight format/protocol version tags

## Deferred V1 Scope

- real app-agnostic desktop audio capture
- real transcription from audio
- post-call diarization from retained audio
- production keychain integration
- richer interactive TUI forms beyond the current CLI-shaped control surface

## V1.1 Scope

- provider retry/backoff policy hardening
- richer TUI workflows for history, template reruns, and consent reminders
- consent and permissions UX
- packaging and distribution hardening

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
- local storage is the default; network use only occurs when the user selects a cloud provider profile

## Success Criteria

- users can open a meeting note in any markdown editor with no product lock-in
- a session can be re-finalized from stored artifacts without recapturing audio
- managed markdown sections can be regenerated without overwriting user-owned sections
- the repository ships with clear dependency boundaries and tests for each core contract

## Acceptance Criteria

- `apps/tui` and `apps/daemon` compile in the workspace
- domain/config/storage/export/provider contracts are documented and covered by tests
- phase-2 contract fixtures exist for note/session/transcript and representative IPC payloads
- markdown export includes frontmatter plus `Summary`, `Decisions`, `Action Items`, and `Transcript`
- markdown and session contracts expose explicit format version fields
- artifact layout matches `Meetings/YYYY/MM/DD/<slug>/...`
- imported sessions can be summarized or re-summarized from stored `transcript.jsonl`
- original imported inputs are copied into the bundle without mutating the source files
- the daemon supports `GetStatus`, `ListSessions`, `GetSession`, `ImportSession`, `RerunSummary`, and `VerifyProfile`
