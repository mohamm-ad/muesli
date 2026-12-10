# Muesli

Muesli is a filesystem-first meeting capture tool for people who want notes they can keep, inspect,
and automate outside a hosted app. It records desktop audio, transcribes meetings with local or
cloud-backed runtimes, and writes Markdown notes plus raw artifacts to folders you control.

Muesli is currently in public preview and ships prebuilt archives for `macOS arm64` and
`Linux x86_64`.

## Why Muesli

Most meeting note products want your recordings, transcripts, and notes to live inside their app,
leaving you with less control over some of your most private data. Muesli takes the opposite
approach:

- your notes are normal Markdown files on disk
- your transcript and audio artifacts stay on disk
- your transcription, diarization, and summarization stack is configurable, so you decide what
  stays local and what gets sent to providers
- your output can plug into Obsidian, Git, shell scripts, or your own tools, and are easily accessible to agents

## Features

- live desktop capture for `macOS` and `Linux`
- microphone and system-audio capture with a local helper per platform
- local transcription with `whisper.cpp` or `NeMo`-style command runtimes
- optional summarization with `Ollama` locally, or with providers like `OpenAI`, `Anthropic`, or `Google`
- optional diarization with `Deepgram` or a local sidecar command
- a terminal dashboard for setup, recording, live transcript progress, and history
- a `muesli setup` wizard that writes a minimal machine-local config
- a `muesli doctor` command that reports readiness, blockers, and next steps
- session presets, last-used setup persistence, transcript import, and summary reruns
- canonical session bundles with `note.md`, `session.toml`, `transcript.jsonl`, and audio artifacts

## How It Works

1. Run `muesli setup` and choose an output folder plus the transcription, summary, and diarization
   providers you want to use. In setup, use `Shift+I` for guided install or discovery of supported
   local runtimes and models.
2. Start `muesli dashboard` to capture a live meeting, or import an existing transcript with
   `muesli import-session`.
3. Muesli starts a local daemon, captures audio through a platform helper, checkpoints live
   transcript updates, and runs a full transcription pass after you stop recording.
4. If enabled, Muesli runs diarization and summarization.
5. Muesli writes the final session bundle to disk.

The default session layout looks like this:

```text
~/Documents/Meetings/YYYY-MM-DD/<slug>/
  note.md
  session.toml
  transcript.jsonl
  audio/
    captured.wav
  artifacts/
    live/
      checkpoints/
    imports/
    finalizations/
```

`note.md` and the session files are the source of truth. The local SQLite index only exists for fast
history lookups and app state such as the last-used setup.

## Installation

### Download A Release

Prebuilt release archives are published on [GitHub Releases](https://github.com/mohamm-ad/muesli/releases).

- `muesli-<version>-macos-arm64.tar.gz`
- `muesli-<version>-linux-x86_64.tar.gz`
- `SHA256SUMS.txt`

### Install From The Terminal

The snippet below downloads the latest archive and checksum list for the current supported platform,
verifies the archive, extracts it into the current directory, and starts first-run setup.

```sh
REPO="mohamm-ad/muesli"
VERSION="$(basename "$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" | sed 's/^v//')"

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) TARGET="macos-arm64" ;;
  Linux-x86_64) TARGET="linux-x86_64" ;;
  *)
    echo "Muesli currently ships prebuilt archives for macOS arm64 and Linux x86_64."
    exit 1
    ;;
esac

curl -fsSL -o "muesli-${VERSION}-${TARGET}.tar.gz" \
  "https://github.com/$REPO/releases/download/v${VERSION}/muesli-${VERSION}-${TARGET}.tar.gz"
curl -fsSL -o "SHA256SUMS.txt" \
  "https://github.com/$REPO/releases/download/v${VERSION}/SHA256SUMS.txt"

awk "/ muesli-${VERSION}-${TARGET}\\.tar\\.gz$/ { print }" SHA256SUMS.txt > \
  "muesli-${VERSION}-${TARGET}.sha256"
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 -c "muesli-${VERSION}-${TARGET}.sha256"
elif command -v sha256sum >/dev/null 2>&1; then
  sha256sum -c "muesli-${VERSION}-${TARGET}.sha256"
else
  echo "Need shasum or sha256sum to verify the archive checksum." >&2
  exit 1
fi
rm "muesli-${VERSION}-${TARGET}.sha256"

tar -xzf "muesli-${VERSION}-${TARGET}.tar.gz"
cd "muesli-${VERSION}-${TARGET}"
./bin/muesli setup
```

On `macOS`, the first live capture may prompt for `Screen Recording` and `Microphone` access.

If `macOS` Gatekeeper blocks the unsigned preview build, run:

```sh
xattr -dr com.apple.quarantine .
```

If you want `muesli` available directly from your shell, add the extracted `bin/` directory to your
`PATH` or symlink the binaries into a directory that is already on your `PATH`.

## Quick Start

After installation:

```sh
./bin/muesli setup
./bin/muesli doctor
./bin/muesli dashboard
```

What these commands do:

- `muesli setup` writes a minimal machine-local config instead of asking you to hand-edit a large file
- `muesli doctor` verifies config paths, capture permissions, helper availability, and provider setup
- `muesli dashboard` launches the terminal UI and auto-starts `muesli-daemon` when needed

Useful follow-up commands:

- `muesli sessions`
- `muesli session <uuid>`
- `muesli import-session ...`
- `muesli rerun-summary ...`
- `muesli verify-selection --kind <kind> --selection-id <id>`

## Runtime And Provider Support

Muesli does not force a single AI backend. You can mix local and hosted components depending on how
you want to trade off cost, privacy, speed, and note quality.

- transcription: `whisper.cpp`, `NeMo`-style external runtimes
- summarization: `Ollama`, `OpenAI`, `Anthropic`, `Google`
- diarization: `Deepgram`, local sidecar executable
- credentials: environment variables, `macOS Keychain`, `Linux Secret Service`

Important notes:

- local runtimes are invoked as external commands; Muesli does not bundle `whisper.cpp`, NeMo, or a
  local diarization sidecar
- `Ollama` stays HTTP-backed at `http://127.0.0.1:11434`
- `muesli setup` can guide repair for common local blockers such as missing `whisper.cpp`, missing
  GGML models, blocked Ollama, or missing Parakeet assets

## Commands

User-facing commands currently include:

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

## Build From Source

If you want to build Muesli yourself:

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p muesli -- setup
cargo run -p muesli -- doctor
cargo run -p muesli -- dashboard
```

To build a distributable archive on the current host:

```sh
scripts/build-release-archive.sh dist
scripts/smoke-release-archive.sh dist/<archive>.tar.gz
```

## Documentation

- [Architecture](docs/architecture.md)
- [Testing](docs/testing.md)
- [Contributing](CONTRIBUTING.md)
- [Example Config](examples/config.example.toml)

## License

`Muesli` is licensed under [AGPL-3.0-only](LICENSE).
