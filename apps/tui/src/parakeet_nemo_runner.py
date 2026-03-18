#!/usr/bin/env python3

import argparse
import json
import sys
from pathlib import Path


def fail(message: str) -> None:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def normalize_device(requested: str, cuda_available: bool) -> str:
    value = (requested or "").strip().lower()
    if not value or value == "auto":
        return "cuda" if cuda_available else "cpu"
    if value == "gpu":
        return "cuda"
    return value


def extract_text(result) -> str:
    text = getattr(result, "text", None)
    if isinstance(text, str):
        return text
    if isinstance(result, str):
        return result
    return str(result)


def extract_segments(result) -> list[dict]:
    timestamp_data = getattr(result, "timestamp", None)
    if not isinstance(timestamp_data, dict):
        timestamp_data = getattr(result, "timestamps", None)
    if not isinstance(timestamp_data, dict):
        return []

    segments = timestamp_data.get("segment")
    if not isinstance(segments, list):
        return []

    normalized = []
    for index, segment in enumerate(segments, start=1):
        if not isinstance(segment, dict):
            continue
        text = str(segment.get("segment", "")).strip()
        start = segment.get("start")
        end = segment.get("end")
        if not text or start is None or end is None:
            continue
        try:
            start_ms = max(0, int(round(float(start) * 1000)))
            end_ms = max(start_ms, int(round(float(end) * 1000)))
        except (TypeError, ValueError):
            continue
        normalized.append(
            {
                "utterance_id": f"nemo-{index:06d}",
                "start_ms": start_ms,
                "end_ms": end_ms,
                "text": text,
                "confidence": None,
            }
        )
    return normalized


def write_jsonl(output_prefix: str, events: list[dict]) -> None:
    output_path = Path(f"{output_prefix}.jsonl")
    with output_path.open("w", encoding="utf-8") as handle:
        for event in events:
            handle.write(json.dumps(event, ensure_ascii=True))
            handle.write("\n")


def write_text(output_prefix: str, text: str) -> None:
    Path(f"{output_prefix}.txt").write_text(f"{text.rstrip()}\n", encoding="utf-8")


def main() -> None:
    parser = argparse.ArgumentParser(description="Managed Parakeet NeMo runner for Museli.")
    parser.add_argument("--model-path", required=True)
    parser.add_argument("--audio-path", required=True)
    parser.add_argument("--output-prefix", required=True)
    parser.add_argument("--device", default="")
    parser.add_argument("--batch-size", type=int, default=1)
    args, _ = parser.parse_known_args()

    audio_path = Path(args.audio_path).expanduser()
    if not audio_path.exists():
        fail(f"audio path does not exist: {audio_path}")

    try:
        import torch
        import nemo.collections.asr as nemo_asr
    except Exception as exc:
        fail(f"failed to import NeMo runtime dependencies: {exc}")

    device = normalize_device(args.device, torch.cuda.is_available())
    model_ref = str(Path(args.model_path).expanduser())
    model_path = Path(model_ref)

    try:
        if model_path.exists():
            asr_model = nemo_asr.models.ASRModel.restore_from(
                restore_path=str(model_path),
                map_location="cpu",
            )
        else:
            asr_model = nemo_asr.models.ASRModel.from_pretrained(model_name=args.model_path)
    except Exception as exc:
        fail(f"failed to load Parakeet model {args.model_path}: {exc}")

    try:
        asr_model = asr_model.to(device)
    except Exception as exc:
        fail(f"failed to move Parakeet model to {device}: {exc}")

    asr_model.eval()
    batch_size = max(1, int(args.batch_size or 1))

    try:
        results = asr_model.transcribe(
            [str(audio_path)],
            batch_size=batch_size,
            timestamps=True,
        )
    except TypeError:
        try:
            results = asr_model.transcribe([str(audio_path)], batch_size=batch_size)
        except Exception as exc:
            fail(f"NeMo transcription failed: {exc}")
    except Exception as exc:
        fail(f"NeMo transcription failed: {exc}")

    if not results:
        fail("NeMo transcription returned no results")

    result = results[0]
    segments = extract_segments(result)
    if segments:
        write_jsonl(args.output_prefix, segments)
        return

    text = extract_text(result).strip()
    if not text:
        fail("NeMo transcription did not return text")
    write_text(args.output_prefix, text)


if __name__ == "__main__":
    main()
