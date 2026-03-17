# oss-meeting-tui

`oss-meeting-tui` is a filesystem-first, open source alternative to Granola-style meeting capture.
The product promise is simple: your meeting notes are files first, app second.

## Thesis

Most meeting note tools trap the useful output inside proprietary surfaces. This repository takes the
opposite approach:

- capture meetings from app-agnostic desktop audio inputs
- transcribe locally or through user-selected runtimes instead of forcing one hosted model
- finalize markdown notes that live in normal folders
- keep artifacts durable and scriptable for Obsidian, Git, shell automation, and custom workflows

## Current Scope

The repository now provides the completed phase-4 desktop slice:

- a real local daemon boundary over a versioned Unix-socket IPC protocol
- a hotkey-first `ratatui` dashboard with a push-driven live transcript surface
- helper-based live capture on `macOS` and `Linux`
- direct local transcription command execution for `whisper.cpp` and `NeMo`-style runtimes
- post-call diarization through `Deepgram` or a local sidecar command
- shared retry/backoff behavior across HTTP-backed verification and summarization calls
- production credential resolution through `macOS Keychain`, `Linux Secret Service`, or environment variables
- split mix-and-match selection for transcription, summarization, diarization, and templates
- reusable session presets plus machine-local last-used setup persistence
- transcript import, rerun, verification, history, and bundle inspection flows from earlier phases
- canonical v4 bundles with `note.md`, `session.toml`, `transcript.jsonl`, `audio/captured.wav`, and live checkpoint artifacts

## Workspace Map

- [apps/tui](/Users/mohammad/Hacking/oss-meeting-tui/apps/tui): `ratatui` control plane
- [apps/daemon](/Users/mohammad/Hacking/oss-meeting-tui/apps/daemon): session orchestration process
- [docs/phase-4-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-4-handbook.md): current implementation guide
- [docs/architecture.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/architecture.md): component model and data flow
- [docs/prd.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/prd.md): product definition
- [docs/testing.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/testing.md): testing bar and CI expectations
- [docs/phase-2-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-2-handbook.md): historical phase-2 guide
- [examples/config.example.toml](/Users/mohammad/Hacking/oss-meeting-tui/examples/config.example.toml): checked-in sample config mirrored by the contract fixture

## Getting Started

1. Install stable Rust with `rustup` or your package manager.
2. Read [docs/phase-4-handbook.md](/Users/mohammad/Hacking/oss-meeting-tui/docs/phase-4-handbook.md).
3. Run `cargo test --workspace --locked`.
4. Run `cargo clippy --workspace --all-targets -- -D warnings`.
5. Run `meeting-tui --config examples/config.example.toml doctor`.
6. Run `meeting-tui --config examples/config.example.toml verify-selection --kind transcription-profile --selection-id local-whisper`.
7. Launch `meeting-tui --config examples/config.example.toml dashboard`.

## Local Runtime Expectations

- transcription profiles own `runtime.command`, optional `runtime.args`, `runtime.model_path`, and optional `runtime.device`
- the daemon invokes local transcription commands directly and sets helper env vars such as `OSS_MEETING_TUI_AUDIO_PATH` and `OSS_MEETING_TUI_OUTPUT_PREFIX`
- local sidecar diarization profiles own a runtime command plus optional `runtime.args`, `runtime.model_path`, and `runtime.device`
- `whisper.cpp` profiles use native-ish `-m`, `-f`, `-otxt`, and `-of` arguments
- `NeMo` profiles are launched as external commands with model/audio/output arguments; a Python entrypoint or wrapper script is acceptable
- key-backed provider profiles may use `credential.keychain.service` plus `credential.keychain.account`
- the capture helper can be overridden with `OSS_MEETING_TUI_CAPTURE_HELPER`
- `macOS` live capture uses `ScreenCaptureKit`, requires `macOS 26+`, and can optionally target a microphone by `AVCaptureDevice.uniqueID` through `OSS_MEETING_TUI_MACOS_MIC_DEVICE_ID`
- `Linux` helper source selection uses `OSS_MEETING_TUI_LINUX_MIC_SOURCE` and `OSS_MEETING_TUI_LINUX_SYSTEM_SOURCE`

## Testing Standard

Every new feature should add the matching test layers:

- unit tests for pure logic
- contract tests for provider adapters
- helper protocol and fake-runtime integration tests for live capture
- markdown snapshot tests when exported note shapes change
- golden fixture updates when public contracts change

## Roadmap

- phase 1: completed hardened foundation, contracts, fixtures, CI, and deterministic test harnesses
- phase 2: completed artifact-first import, rerun, verification, and local session management
- phase 3: completed live capture, mix-and-match setup selection, persistent presets, and push dashboard updates
- phase 4: completed post-call diarization hardening, provider retry policy, and production keychain support
- phase 5: packaging, permissions UX, and contributor hardening

## License

This repository is intended to ship under `AGPL-3.0-only`, with a future commercial track for hosted
or proprietary derivatives. See `LICENSE` and `CONTRIBUTING.md` for repository expectations.
