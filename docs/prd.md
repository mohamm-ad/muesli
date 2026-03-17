# Product Requirements Document

## Summary

`oss-meeting-tui` is an open source, local-first meeting capture tool for people who want plain files
instead of a closed note silo. The core user promise is: `your meeting notes are files first, app second`.

The v1 product is a desktop-focused system for:

- capturing meeting audio from app-agnostic desktop sources
- transcribing and finalizing notes with post-call diarization
- generating markdown summaries with BYOK or local AI backends
- storing all meeting artifacts in folders the user already controls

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

1. Start a session from the TUI, select a provider profile, and choose an output root.
2. Capture system audio and microphone audio while a live transcript is shown.
3. Stop the session and run post-call finalization.
4. Write `note.md`, `session.toml`, `transcript.jsonl`, and optional retained audio artifacts.
5. Re-run summarization with a different template or provider profile without losing user edits outside
   managed markdown sections.

## V1 Scope

- `macOS + Linux` desktop support
- background daemon plus `ratatui` control plane
- hybrid local-first mode
- BYOK profiles for `OpenAI`, `Deepgram`, `Anthropic`, and `Ollama`
- optional local diarization sidecar contract
- markdown output with deterministic regeneration markers
- local SQLite metadata index
- API key verification and key-reference storage model
- explicit phase-1 contract fixtures and lightweight format/protocol version tags

## V1.1 Scope

- real platform capture backends beyond the current stubs
- real cloud provider HTTP adapters
- provider retry/backoff policy hardening
- richer TUI workflows for history, template reruns, and consent reminders
- production keychain integration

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
- domain/config/storage/export/pipeline contracts are documented and covered by tests
- phase-1 contract fixtures exist for note/session/transcript and representative IPC payloads
- markdown export includes frontmatter plus `Summary`, `Decisions`, `Action Items`, and `Transcript`
- markdown and session contracts expose explicit format version fields
- artifact layout matches `Meetings/YYYY/MM/DD/<slug>/...`
- a deterministic integration test covers `transcribe -> diarize -> summarize -> export`
