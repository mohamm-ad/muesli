# ADR 0001: Core Architecture

## Status

Accepted

## Context

The repository needs to support app-agnostic desktop capture, BYOK providers, markdown-native export,
and strong post-call finalization without locking business logic into the UI or any single provider.

## Decision

- use a Rust workspace with `apps/tui` and `apps/daemon`
- keep business models in pure crates
- treat markdown and artifact files as the user-owned source of truth
- use SQLite only as a local index/cache
- prioritize post-call diarization quality over perfect live diarization
- store provider credentials by reference, not as raw values in config files
- keep future mobile support at the contract level only for v1
- add lightweight format/protocol version tags before real integrations land
- treat checked-in contract fixtures as normative for phase 1

## Consequences

- the pipeline can be tested deterministically without real capture backends
- platform capture and provider work can be developed independently
- note regeneration can preserve user-authored content outside managed sections
- the repository has slightly more up-front structure, but less future coupling
