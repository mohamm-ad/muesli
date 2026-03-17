# oss-meeting-tui

`oss-meeting-tui` is a filesystem-first, open source alternative to Granola-style meeting capture.
The product promise is simple: your meeting notes are files first, app second.

## Thesis

Most meeting note tools trap the useful output inside proprietary surfaces. This repository takes the
opposite approach:

- capture and transcribe meetings from app-agnostic desktop audio inputs
- finalize high-quality markdown notes that live in normal folders
- support BYOK providers and local engines instead of forcing a single vendor
- keep artifacts durable and scriptable for Obsidian, Git, shell automation, and custom workflows

## Current Scope

The repository now provides the completed phase-2 artifact-first desktop slice:

- a real local daemon boundary over a versioned Unix-socket IPC protocol
- a TUI control plane that auto-starts the daemon when needed
- transcript-first session import from `jsonl`, `srt`, or `vtt`
- optional copied audio attachment for provenance and future phases
- session history and session detail views backed by canonical bundles plus a local SQLite index
- real BYOK profile verification for `OpenAI`, `Google`, `Anthropic`, `Deepgram`, and `Ollama`
- transcript-based summarization/reruns for `OpenAI`, `Google`, `Anthropic`, and `Ollama`
- canonical v2 bundle fixtures for `note.md`, `session.toml`, `transcript.jsonl`, and IPC envelopes
- provider adapter contract tests with mocked HTTP servers

## V1 Feature Goals

- app-agnostic desktop capture for `macOS + Linux`
- hybrid local-first storage and processing
- strong post-call diarization in finalized notes
- AI summarization with re-runnable templates
- BYOK model selection and verification
- markdown-native output with deterministic regeneration rules

## Non-Goals For V1

- Windows support
- iOS or Android apps
- browser UI
- cloud sync or hosted storage
- calendar integrations
- multi-user collaboration

## Workspace Map

- [apps/tui](/Users/mohammad/Hacking/oss-meeting-tui/apps/tui): `ratatui` control plane
- [apps/daemon](/Users/mohammad/Hacking/oss-meeting-tui/apps/daemon): session orchestration process
- [docs/prd.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/prd.md): product definition
- [docs/architecture.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/architecture.md): component model and data flow
- [docs/phase-2-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-2-handbook.md): current implementation guide and deferred work
- [docs/repo-layout.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/repo-layout.md): workspace boundaries
- [docs/testing.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/testing.md): testing bar and CI expectations
- [docs/phase-1-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-1-handbook.md): phase-1 source of truth for future devs
- [CONTRIBUTING.md](/Users/mohammad/Hacking/oss-meeting-tui/CONTRIBUTING.md): contribution and contract-change expectations
- [examples/config.example.toml](/Users/mohammad/Hacking/oss-meeting-tui/examples/config.example.toml): checked-in sample config mirrored by the contract fixture

## Getting Started

1. Install stable Rust with `rustup` or your package manager.
2. Read `docs/phase-2-handbook.md`.
3. Run `cargo test --workspace --locked`.
4. Run `cargo clippy --workspace --all-targets -- -D warnings`.
5. Use `meeting-tui --config examples/config.example.toml doctor` to inspect the local setup.
6. Start from the docs in `docs/` before building new features.

## Testing Standard

Every new feature should add the matching test layers:

- unit tests for pure logic
- contract tests for provider adapters
- integration tests for end-to-end flows
- markdown snapshot tests when exported note shapes change
- golden fixture updates when public contracts change

## Roadmap

- phase 1: completed hardened foundation, contracts, fixtures, CI, and deterministic test harnesses
- phase 2: completed artifact-first import, rerun, verification, and local session management
- phase 3: macOS and Linux live capture backends plus live transcript plumbing
- phase 4: post-call diarization hardening, provider retry policy, and production keychain support
- phase 5: packaging, permissions UX, and contributor hardening

## License

This repository is intended to ship under `AGPL-3.0-only`, with a future commercial track for hosted
or proprietary derivatives. See `LICENSE` and `CONTRIBUTING.md` for repository expectations.
