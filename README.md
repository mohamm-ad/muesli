# Museli

`Museli` is a filesystem-first, open source alternative to Granola-style meeting capture.
The product promise is simple: your meeting notes are files first, app second.

## Thesis

Most meeting note tools trap the useful output inside proprietary surfaces. This repository takes the
opposite approach:

- capture meetings from app-agnostic desktop audio inputs
- transcribe locally or through user-selected runtimes instead of forcing one hosted model
- finalize markdown notes that live in normal folders
- keep artifacts durable and scriptable for Obsidian, Git, shell automation, and custom workflows

## Current Scope

The repository now provides the completed phase-5 desktop slice:

- a real local daemon boundary over a versioned Unix-socket IPC protocol
- a hotkey-first `ratatui` dashboard with a push-driven live transcript surface
- a dedicated `museli setup` wizard that writes a minimal machine-local starter config
- guided local repair inside setup for `whisper.cpp`, `Parakeet NeMo`, and `Ollama` when the selected runtime is missing or blocked
- readiness-oriented `doctor` output that reports blockers, warnings, and next actions
- helper-based live capture on `macOS` and `Linux`
- direct local transcription command execution for `whisper.cpp` and `NeMo`-style runtimes
- post-call diarization through `Deepgram` or a local sidecar command
- shared retry/backoff behavior across HTTP-backed verification and summarization calls
- production credential resolution through `macOS Keychain`, `Linux Secret Service`, or environment variables
- split mix-and-match selection for transcription, summarization, diarization, and templates
- customizable note templates that keep Museli's structured summary schema while letting users tune prompt and instructions
- reusable session presets plus machine-local last-used setup persistence
- transcript import, rerun, verification, history, and bundle inspection flows from earlier phases
- release archive packaging for `macOS arm64` and `Linux x86_64`
- canonical v4 bundles with `note.md`, `session.toml`, `transcript.jsonl`, `audio/captured.wav`, and live checkpoint artifacts

## Workspace Map

- [apps/tui](apps/tui): `ratatui` control plane
- [apps/daemon](apps/daemon): session orchestration process
- [docs/phase-5-handbook.md](docs/phase-5-handbook.md): current implementation guide
- [docs/architecture.md](docs/architecture.md): component model and data flow
- [docs/prd.md](docs/prd.md): product definition
- [docs/testing.md](docs/testing.md): testing bar and CI expectations
- [scripts/build-release-archive.sh](scripts/build-release-archive.sh): release archive builder
- [scripts/smoke-release-archive.sh](scripts/smoke-release-archive.sh): packaged smoke test
- [examples/config.example.toml](examples/config.example.toml): checked-in sample config mirrored by the contract fixture

## Getting Started

1. Install stable Rust with `rustup` or your package manager.
2. Read [docs/phase-5-handbook.md](docs/phase-5-handbook.md).
3. Run `cargo test --workspace --locked`.
4. Run `cargo clippy --workspace --all-targets -- -D warnings`.
5. Run `cargo run -p museli -- setup` to generate a local starter config.
6. Run `cargo run -p museli -- doctor`.
7. Run `cargo run -p museli -- dashboard`.

## Release Archives

Phase 5 ships release archives rather than package-manager installers.

- Build an archive on the current host with `scripts/build-release-archive.sh dist`
- Smoke-test the packaged output with `scripts/smoke-release-archive.sh dist/<archive>.tar.gz`
- The archive layout is:
  - `bin/museli`
  - `bin/museli-daemon`
  - `bin/museli-capture-<platform>-helper`
  - `share/museli/config.example.toml`
  - `README.md`
  - `LICENSE`

## Local Runtime Expectations

- transcription profiles own `runtime.command`, optional `runtime.args`, `runtime.model_path`, and optional `runtime.device`
- Ollama summarization stays HTTP-backed at `http://127.0.0.1:11434`; setup can help install/start Ollama and pull the selected local model, but no Ollama command path is stored in config
- the daemon invokes local transcription commands directly and sets helper env vars such as `MUSELI_AUDIO_PATH` and `MUSELI_OUTPUT_PREFIX`
- local sidecar diarization profiles own a runtime command plus optional `runtime.args`, `runtime.model_path`, and `runtime.device`
- the local sidecar is an external executable boundary; Museli does not install or bundle it, so the configured command must already exist on `PATH` or be an absolute path
- `whisper.cpp` profiles use native-ish `-m`, `-f`, `-otxt`, and `-of` arguments
- `NeMo` profiles are launched as external commands with model/audio/output arguments; a Python entrypoint or wrapper script is acceptable, and setup can install a managed Linux runner plus download the default Parakeet `.nemo` checkpoint
- key-backed provider profiles may use `credential.keychain.service` plus `credential.keychain.account`
- summary templates own `system_prompt` and `output_instructions`; setup can keep the default template or write one managed custom template while preserving Museli's fixed summary/decisions/action-items structure
- the capture helper can be overridden with `MUSELI_CAPTURE_HELPER`
- `macOS` live capture uses Core Audio system-audio taps plus an `AVAudioEngine` microphone tap, records per-source `48 kHz` mono WAV artifacts, and renders the final `16 kHz` Whisper input offline after stop
- `Linux` helper source selection uses `MUSELI_LINUX_MIC_SOURCE` and `MUSELI_LINUX_SYSTEM_SOURCE`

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
- phase 5: completed packaging, permissions UX, and contributor hardening

## License

This repository is intended to ship under `AGPL-3.0-only`, with a future commercial track for hosted
or proprietary derivatives. See `LICENSE` and `CONTRIBUTING.md` for repository expectations.
