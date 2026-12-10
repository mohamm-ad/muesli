# Phase 5 Handbook

## Goal

Phase 5 hardens the phase-4 desktop slice for real testing and early distribution:

- release archive packaging for `macOS arm64` and `Linux x86_64`
- a dedicated `muesli setup` wizard for first-run configuration
- readiness-oriented `doctor` output and dashboard onboarding fallback
- contributor and release smoke coverage for the packaged binaries

## User-Facing Commands

- `muesli setup`
- `muesli doctor`
- `muesli dashboard`
- `muesli sessions`
- `muesli session <uuid>`
- `muesli import-session ...`
- `muesli rerun-summary ...`
- `muesli verify-selection --kind <kind> --selection-id <id>`
- `muesli-daemon doctor`
- `muesli-daemon --config <path> serve`

## Setup Model

`muesli setup` writes a minimal machine-local config instead of copying the exhaustive example file.

The wizard collects:

- config path and output root
- a default local transcription runtime plus command/model/device details
- summarization and optional diarization defaults
- an optional note-template choice when summarization is enabled
- capture source defaults
- optional default preset seeding in `session-presets.toml`

The wizard writes:

- `config.toml` with only the selected profiles and defaults
- `templates.default` plus one managed custom template when the user creates custom note instructions
- optional `session-presets.toml` containing one default preset

## Readiness Model

`muesli doctor` now prints a readiness report rather than a raw environment dump.

The report classifies checks as:

- `READY`
- `WARN`
- `BLOCKED`

Checks cover:

- config presence and parseability
- output/config/preset paths
- capture helper availability
- capture permission states
- selected transcription, summarization, diarization, template, and preset verification

Setup also supports guided local repair for the most common local blockers:

- `whisper.cpp` runtime install/discovery
- GGML Whisper model download/discovery
- managed `Parakeet NeMo` runner install/discovery on `Linux`
- Parakeet `.nemo` model download/discovery
- `Ollama` install/start on `macOS` via `Homebrew`
- local Ollama model pull through the Ollama API once the service is running

`muesli dashboard` routes into the setup wizard when the current machine-local setup is missing or blocked.

## Release Archive Layout

Phase-5 release archives are produced by `scripts/build-release-archive.sh` and include:

```text
muesli-<version>-<target>/
  bin/
    muesli
    muesli-daemon
    muesli-capture-<platform>-helper
  share/
    muesli/
      config.example.toml
  README.md
  LICENSE
```

The packaged smoke path is:

1. extract the archive
2. run `muesli --config share/muesli/config.example.toml doctor`
3. run `muesli setup --help`
4. run `muesli --config share/muesli/config.example.toml sessions` to verify daemon auto-start from the packaged `bin/` layout

## Testing Expectations

Required local checks:

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `lychee --root-dir / README.md docs/*.md`
- `scripts/build-release-archive.sh dist`
- `scripts/smoke-release-archive.sh dist/<archive>.tar.gz`

Phase-5-specific coverage includes:

- config rendering round-trips for the starter config writer
- readiness classification tests
- CLI coverage for `setup --help` and readiness-oriented `doctor`
- packaged companion-binary resolution tests for the TUI and daemon
