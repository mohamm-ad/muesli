# Architecture

## Core Model

The repository is organized around a clean split:

- `apps/tui` is the file-first control surface and local daemon client
- `apps/daemon` owns bundle creation, summary reruns, and background work
- pure crates model meeting state, provider contracts, storage, and markdown export
- platform and provider crates stay replaceable behind stable interfaces

## Component Responsibilities

- `domain`: pure session, transcript, provider, and summary models
- `config`: on-disk configuration, profile validation, output-root rules
- `ipc`: request/event schema between TUI and daemon
- `storage`: artifact layout and SQLite session index
- `pipeline`: orchestration for transcription, diarization, summary generation, and export
- `export-markdown`: canonical note rendering and managed-section regeneration
- `provider-api`: traits and request/response contracts for external or local AI services
- `capture-*`: platform capture implementations behind a common abstraction
- `services/pyannote-sidecar`: optional local diarization boundary

In phase 2, the daemon uses the provider crates directly for profile verification and transcript-based
summary generation. The wired provider set is `OpenAI`, `Google`, `Anthropic`, `Deepgram`
verification-only, and `Ollama`. Live capture and audio transcription remain deferred.

## Storage Model

The canonical per-session layout is:

```text
Meetings/YYYY/MM/DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
  artifacts/
    imports/
    finalizations/
```

`note.md` plus the session artifacts are the user-owned source of truth. SQLite exists only for fast local
lookup, history, and app-level indexing.

The persisted bundle is lightly versioned:

- `session.toml` carries `format_version = 2`
- note frontmatter carries `format_version: 2`
- `transcript.jsonl` is versioned by the bundle/session contract rather than by a per-line field

## Markdown Regeneration Contract

The exporter uses HTML comment markers around managed sections:

- `<!-- managed:summary:start -->`
- `<!-- managed:summary:end -->`
- equivalent markers for decisions, action items, and transcript

Re-finalization only replaces content inside those markers. User-authored content outside the markers is
preserved as-is.

## Provider Model

- provider crates expose model defaults and adapter implementations
- provider credentials are stored as references, not raw values
- the pipeline depends on `provider-api` traits, never on concrete SDKs
- local engines and cloud providers use the same logical request/response contract

## IPC Model

Daemon/TUI messages are wrapped in a versioned request/response/event envelope:

- `protocol_version = 2`
- client payloads are `DaemonRequest`
- server payloads are `DaemonResponse` or `DaemonEvent`

The current request set is:

- `GetStatus`
- `ListSessions`
- `GetSession`
- `ImportSession`
- `RerunSummary`
- `VerifyProfile`

This keeps protocol evolution explicit while allowing the TUI to auto-start and connect to a long-lived
local daemon.

## Component Diagram

```mermaid
flowchart LR
    TUI["apps/tui"] --> IPC["crates/ipc"]
    IPC --> DAEMON["apps/daemon"]
    DAEMON --> STORAGE["crates/storage"]
    DAEMON --> EXPORT["crates/export-markdown"]
    DAEMON --> PROVIDERS["crates/provider-*"]
    DAEMON -. deferred .-> CAPTURE["crates/capture-*"]
    PROVIDERS -. optional .-> SIDE["services/pyannote-sidecar"]
    STORAGE --> FILES["Markdown + JSONL + TOML artifacts"]
    STORAGE --> DB["SQLite index/cache"]
```

## Sequence Diagram

```mermaid
sequenceDiagram
    participant T as TUI
    participant D as Daemon
    participant S as Summary Providers
    participant X as Exporter
    participant F as Filesystem

    T->>D: ImportSession(transcript, optional audio, profile, template)
    D->>F: copy source inputs into canonical bundle
    D->>S: summarize stored transcript (optional)
    D->>X: render or regenerate note.md
    X->>F: write note.md/session.toml/transcript.jsonl
    D-->>T: progress events + import result
    T->>D: RerunSummary(profile, template)
    D->>S: summarize existing transcript.jsonl
    D->>X: regenerate managed markdown sections
    X->>F: update note.md + finalization receipt
    D-->>T: progress events + rerun result
```

## Dependency Rules

- provider crates cannot depend on `apps/tui`
- platform capture crates cannot depend on summarization crates
- `export-markdown` cannot perform network IO
- `domain` stays pure and easy to test
- `pipeline` orchestrates behavior but should avoid owning platform or UI details
