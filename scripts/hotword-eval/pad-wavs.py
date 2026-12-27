#!/usr/bin/env python3
"""Pad 16 kHz mono PCM16 WAVs with leading/trailing silence.

The ReazonSpeech offline decode truncates word onsets when speech starts
almost immediately (TTS output has only ~80 ms of leading silence, and e.g.
クバネティス decoded as キス without padding). 400 ms of silence at both ends
restores the onsets. Usage:

    pad-wavs.py --src DIR --dst DIR [--pad-ms 400]
"""

from __future__ import annotations

import argparse
import os
import struct
import sys
import wave
from pathlib import Path


def pad_dir(src: Path, dst: Path, pad_ms: int) -> int:
    # The copies are voice recordings: new directories and files are owner-only.
    previous = os.umask(0o077)
    try:
        return _pad_dir(src, dst, pad_ms)
    finally:
        os.umask(previous)


def _pad_dir(src: Path, dst: Path, pad_ms: int) -> int:
    dst.mkdir(parents=True, exist_ok=True)
    pad = b"\x00\x00" * (16_000 * pad_ms // 1000)
    count = 0
    for wav_path in sorted(src.glob("*.wav")):
        with wave.open(str(wav_path)) as reader:
            if (
                reader.getnchannels() != 1
                or reader.getsampwidth() != 2
                or reader.getframerate() != 16_000
            ):
                raise SystemExit(f"{wav_path}: expected mono PCM16 16 kHz")
            frames = reader.readframes(reader.getnframes())
        # Replacing also makes a copy from an earlier run private.
        partial = dst / f".{wav_path.name}.partial"
        try:
            with wave.open(str(partial), "wb") as writer:
                writer.setnchannels(1)
                writer.setsampwidth(2)
                writer.setframerate(16_000)
                writer.writeframes(pad + frames + pad)
            partial.replace(dst / wav_path.name)
        finally:
            partial.unlink(missing_ok=True)
        count += 1
    if count == 0:
        raise SystemExit(f"no .wav files found in {src}")
    return count


def self_test() -> int:
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "src"
        dst = Path(tmp) / "dst"
        src.mkdir()
        with wave.open(str(src / "a.wav"), "wb") as writer:
            writer.setnchannels(1)
            writer.setsampwidth(2)
            writer.setframerate(16_000)
            writer.writeframes(struct.pack("<4h", 100, -100, 100, -100))
        dst = Path(tmp) / "new" / "dst"
        reused = Path(tmp) / "reused"
        reused.mkdir()
        (reused / "a.wav").write_bytes(b"from an earlier run")
        (reused / "a.wav").chmod(0o644)
        previous = os.umask(0o022)
        try:
            pad_dir(src, dst, 100)
            pad_dir(src, reused, 100)
        finally:
            restored = os.umask(previous)
        assert restored == 0o022, f"umask left at {restored:o}"
        for path, mode in ((dst.parent, 0o700), (dst, 0o700), (dst / "a.wav", 0o600),
                           (reused / "a.wav", 0o600)):
            actual = path.stat().st_mode & 0o777
            assert actual == mode, f"{path}: expected {mode:o}, got {actual:o}"
        with wave.open(str(dst / "a.wav")) as reader:
            frames = reader.readframes(reader.getnframes())
        silence = bytes(2 * (16_000 * 100 // 1000))
        expected = silence + struct.pack("<4h", 100, -100, 100, -100) + silence
        assert frames == expected, "expected silence, then the source frames, then silence"
        assert (reused / "a.wav").read_bytes() == (dst / "a.wav").read_bytes()
        assert [path.name for path in reused.iterdir()] == ["a.wav"]
    print("OK")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--src", type=Path)
    parser.add_argument("--dst", type=Path)
    parser.add_argument("--pad-ms", type=int, default=400)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.src is None or args.dst is None:
        parser.error("--src and --dst are required unless --self-test")
    count = pad_dir(args.src, args.dst, args.pad_ms)
    print(f"padded {count} WAVs with {args.pad_ms} ms silence into {args.dst}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
