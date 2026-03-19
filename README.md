# Museli

Museli is a filesystem-first meeting capture tool for people who want notes they can keep, inspect,
and automate outside a hosted app. It records desktop audio, transcribes meetings with local or
cloud-backed runtimes, and writes Markdown notes plus raw artifacts to folders you control.

Museli is currently in public preview and ships prebuilt archives for `macOS arm64` and
`Linux x86_64`.

## Why Museli

Most meeting note products want your recordings, transcripts, and notes to live inside their app,
leaving you with less control over some of your most private data. Museli takes the opposite
approach:

- your notes are normal Markdown files on disk
- your transcript and audio artifacts stay on disk
- your transcription, diarization, and summarization stack is configurable, so you decide what
  stays local and what gets sent to providers
- your output can plug into Obsidian, Git, shell scripts, or your own tools, and stays easy for
  agents to access

## Features

- live desktop capture for `macOS` and `Linux`
- microphone and system-audio capture with a local helper per platform
- local transcription with `whisper.cpp` or `NeMo`-style command runtimes
- optional summarization with `Ollama` locally, or with providers like `OpenAI`, `Anthropic`, or `Google`
- optional diarization with `Deepgram` or a local sidecar command
- a terminal dashboard for setup, recording, live transcript progress, and history
- a `museli setup` wizard that writes a minimal machine-local config
- a `museli doctor` command that reports readiness, blockers, and next steps
- session presets, last-used setup persistence, transcript import, and summary reruns
- canonical session bundles with `note.md`, `session.toml`, `transcript.jsonl`, and audio artifacts

## How It Works

1. Run `museli setup` and choose an output folder plus the transcription, summary, and diarization
   providers you want to use. In setup, use `Shift+I` for guided install or discovery of supported
   local runtimes and models.
2. Start `museli dashboard` to capture a live meeting, or import an existing transcript with
   `museli import-session`.
3. Museli starts a local daemon, captures audio through a platform helper, checkpoints live
   transcript updates, and runs a full transcription pass after you stop recording.
4. If enabled, Museli runs diarization and summarization.
5. Museli writes the final session bundle to disk.

The default session layout looks like this:

```text
~/Documents/Meetings/YYYY/MM/DD/<slug>/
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

Prebuilt release archives are published on [GitHub Releases](https://github.com/mohamm-ad/museli/releases).

- `museli-<version>-macos-arm64.tar.gz`
- `museli-<version>-linux-x86_64.tar.gz`
- `SHA256SUMS.txt`

### Install From The Terminal

The snippet below downloads the latest archive and checksum list for the current supported platform,
verifies the archive, extracts it into the current directory, and starts first-run setup.

```sh
REPO="mohamm-ad/museli"
VERSION="$(basename "$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" | sed 's/^v//')"

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) TARGET="macos-arm64" ;;
  Linux-x86_64) TARGET="linux-x86_64" ;;
  *)
    echo "Museli currently ships prebuilt archives for macOS arm64 and Linux x86_64."
    exit 1
    ;;
esac

curl -fsSL -o "museli-${VERSION}-${TARGET}.tar.gz" \
  "https://github.com/$REPO/releases/download/v${VERSION}/museli-${VERSION}-${TARGET}.tar.gz"
curl -fsSL -o "SHA256SUMS.txt" \
  "https://github.com/$REPO/releases/download/v${VERSION}/SHA256SUMS.txt"

awk "/ museli-${VERSION}-${TARGET}\\.tar\\.gz$/ { print }" SHA256SUMS.txt > \
  "museli-${VERSION}-${TARGET}.sha256"
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 -c "museli-${VERSION}-${TARGET}.sha256"
elif command -v sha256sum >/dev/null 2>&1; then
  sha256sum -c "museli-${VERSION}-${TARGET}.sha256"
else
  echo "Need shasum or sha256sum to verify the archive checksum." >&2
  exit 1
fi
rm "museli-${VERSION}-${TARGET}.sha256"

tar -xzf "museli-${VERSION}-${TARGET}.tar.gz"
cd "museli-${VERSION}-${TARGET}"
./bin/museli setup
```

On `macOS`, the first live capture may prompt for `Screen Recording` and `Microphone` access.

If `macOS` Gatekeeper blocks the unsigned preview build, run:

```sh
xattr -dr com.apple.quarantine .
```

If you want `museli` available directly from your shell, add the extracted `bin/` directory to your
`PATH` or symlink the binaries into a directory that is already on your `PATH`.

## Quick Start

After installation:

```sh
./bin/museli setup
./bin/museli doctor
./bin/museli dashboard
```

What these commands do:

- `museli setup` writes a minimal machine-local config instead of asking you to hand-edit a large file
- `museli doctor` verifies config paths, capture permissions, helper availability, and provider setup
- `museli dashboard` launches the terminal UI and auto-starts `museli-daemon` when needed

Useful follow-up commands:

- `museli sessions`
- `museli session <uuid>`
- `museli import-session ...`
- `museli rerun-summary ...`
- `museli verify-selection --kind <kind> --selection-id <id>`

## Runtime And Provider Support

Museli does not force a single AI backend. You can mix local and hosted components depending on how
you want to trade off cost, privacy, speed, and note quality.

- transcription: `whisper.cpp`, `NeMo`-style external runtimes
- summarization: `Ollama`, `OpenAI`, `Anthropic`, `Google`
- diarization: `Deepgram`, local sidecar executable
- credentials: environment variables, `macOS Keychain`, `Linux Secret Service`

Important notes:

- local runtimes are invoked as external commands; Museli does not bundle `whisper.cpp`, NeMo, or a
  local diarization sidecar
- `Ollama` stays HTTP-backed at `http://127.0.0.1:11434`
- `museli setup` can guide repair for common local blockers such as missing `whisper.cpp`, missing
  GGML models, blocked Ollama, or missing Parakeet assets

## Commands

User-facing commands currently include:

- `museli setup`
- `museli doctor`
- `museli dashboard`
- `museli sessions`
- `museli session <uuid>`
- `museli import-session ...`
- `museli rerun-summary ...`
- `museli verify-selection --kind <kind> --selection-id <id>`
- `museli-daemon doctor`
- `museli-daemon --config <path> serve`

## Build From Source

If you want to build Museli yourself:

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p museli -- setup
cargo run -p museli -- doctor
cargo run -p museli -- dashboard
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

`Museli` is licensed under [AGPL-3.0-only](LICENSE).
