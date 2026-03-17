# Architecture

## Core Model

The repository is organized around a clean split:

- `apps/tui` controls configuration, session lifecycle, and visibility
- `apps/daemon` owns session orchestration and background work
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

## Storage Model

The canonical per-session layout is:

```text
Meetings/YYYY/MM/DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
  artifacts/
```

`note.md` plus the session artifacts are the user-owned source of truth. SQLite exists only for fast local
lookup, history, and app-level indexing.

The persisted bundle is lightly versioned:

- `session.toml` carries `format_version = 1`
- note frontmatter carries `format_version: 1`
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

Daemon/TUI messages are wrapped in a versioned envelope:

- `protocol_version = 1`
- `payload = DaemonRequest | DaemonEvent`

This keeps phase 1 lightweight while making later protocol evolution explicit.

## Component Diagram

```mermaid
flowchart LR
    TUI["apps/tui"] --> IPC["crates/ipc"]
    IPC --> DAEMON["apps/daemon"]
    DAEMON --> PIPELINE["crates/pipeline"]
    PIPELINE --> CAPTURE["crates/capture-*"]
    PIPELINE --> PROVIDERS["crates/provider-*"]
    PIPELINE --> STORAGE["crates/storage"]
    PIPELINE --> EXPORT["crates/export-markdown"]
    PROVIDERS --> SIDE["services/pyannote-sidecar (optional)"]
    STORAGE --> FILES["Markdown + JSONL + TOML artifacts"]
    STORAGE --> DB["SQLite index/cache"]
```

## Sequence Diagram

```mermaid
sequenceDiagram
    participant T as TUI
    participant D as Daemon
    participant C as Capture Backend
    participant P as Pipeline
    participant S as Summary/Diarization Providers
    participant X as Exporter
    participant F as Filesystem

    T->>D: start session
    D->>C: open capture sources
    C-->>D: normalized audio chunks
    D->>P: submit transcript work
    P-->>T: live transcript updates
    T->>D: stop session
    D->>P: finalize session
    P->>S: post-call diarization
    P->>S: summary generation
    P->>X: render markdown
    X->>F: write note.md/session.toml/transcript.jsonl
    P-->>T: finalization complete
```

## Dependency Rules

- provider crates cannot depend on `apps/tui`
- platform capture crates cannot depend on summarization crates
- `export-markdown` cannot perform network IO
- `domain` stays pure and easy to test
- `pipeline` orchestrates behavior but should avoid owning platform or UI details
