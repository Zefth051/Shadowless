#!/usr/bin/env python3
"""Prepare third-party runtime files (FFmpeg + libmpv) and mpv COFF import lib."""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import subprocess
import sys
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
from release_info import PAYLOAD_DIR, PORTABLE_NAME  # noqa: E402

FFMPEG_FILES = {
    "ffmpeg.exe",
    "ffprobe.exe",
    "avcodec-63.dll",
    "avdevice-63.dll",
    "avfilter-12.dll",
    "avformat-63.dll",
    "avutil-61.dll",
    "swresample-7.dll",
    "swscale-10.dll",
    "LICENSE.FFmpeg.txt",
}

MPV_FILES = {
    "libmpv-2.dll",
}


def runtime_target_rel(rel: str) -> str | None:
    """Return the staged destination path for reusable third-party files, or None to skip."""
    base = rel[len("runtime/"):] if rel.startswith("runtime/") else rel
    if base == "LICENSE.FFmpeg.txt":
        return "LICENSE.FFmpeg.txt"
    if base in FFMPEG_FILES or base in MPV_FILES:
        return f"runtime/{base}"
    return None


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def resolve_pkg_zip(pkg_reuse: str) -> pathlib.Path:
    p = pathlib.Path(pkg_reuse)
    if p.is_dir():
        return p / PORTABLE_NAME
    return p


def detect_prefix(zf: zipfile.ZipFile) -> str:
    if f"{PAYLOAD_DIR}/SHA256SUMS.txt" in zf.namelist():
        return f"{PAYLOAD_DIR}/"
    raise RuntimeError("Could not find SHA256SUMS.txt inside reusable Portable ZIP")


def generate_import_lib(dll_path: pathlib.Path, out_dir: pathlib.Path, stem: str) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    def_path = out_dir / f"{stem}.def"
    lib_path = out_dir / f"{stem}.lib"
    exports_out = subprocess.check_output(
        ["llvm-readobj", "--coff-exports", str(dll_path)],
        text=True,
    )
    names = []
    for line in exports_out.splitlines():
        stripped = line.strip()
        if stripped.startswith("Name:"):
            name = stripped.split("Name:", 1)[1].strip()
            if name:
                names.append(name)
    if not names:
        raise RuntimeError(f"No COFF exports found in {dll_path}")
    def_lines = [f"LIBRARY {dll_path.name}", "EXPORTS", *names, ""]
    def_path.write_text("\n".join(def_lines), encoding="ascii")
    subprocess.check_call(
        [
            "llvm-lib",
            f"/def:{def_path}",
            "/machine:x64",
            f"/out:{lib_path}",
        ]
    )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--pkg-reuse-dir",
        default=os.environ.get("PKG_REUSE_DIR", ""),
        help="Directory containing (or path to) pinned Portable ZIP to reuse FFmpeg/libmpv from.",
    )
    parser.add_argument(
        "--work-dir",
        default=os.environ.get("WORK_DIR", ""),
        help="Working directory for stage/ and mpv-import/.",
    )
    parser.add_argument(
        "--skip-import-libs",
        action="store_true",
        help="Skip generating mpv.lib via llvm-readobj/llvm-lib.",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    if not args.pkg_reuse_dir:
        raise SystemExit("PKG_REUSE_DIR or --pkg-reuse-dir is required")
    if not args.work_dir:
        raise SystemExit("WORK_DIR or --work-dir is required")

    pkg_zip = resolve_pkg_zip(args.pkg_reuse_dir)
    work_dir = pathlib.Path(args.work_dir)
    stage = work_dir / "stage"

    if not pkg_zip.is_file():
        raise FileNotFoundError(f"Reusable Portable ZIP not found: {pkg_zip}")

    stage.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(pkg_zip, "r") as zf:
        prefix = detect_prefix(zf)
        sums_text = zf.read(f"{prefix}SHA256SUMS.txt").decode("utf-8")
        expected_hashes = {}
        for line in sums_text.splitlines():
            line = line.strip()
            if not line:
                continue
            digest, path = line.split(None, 1)
            path = path.lstrip("*").replace("\\", "/")
            expected_hashes[path] = digest.lower()

        extracted = 0
        for info in zf.infolist():
            if info.is_dir() or not info.filename.startswith(prefix):
                continue
            rel = info.filename[len(prefix):]
            dest_rel = runtime_target_rel(rel)
            if dest_rel is None:
                continue
            data = zf.read(info.filename)
            actual = sha256_bytes(data)
            exp = expected_hashes.get(rel)
            if exp is None:
                raise RuntimeError(f"Missing hash in SHA256SUMS.txt for {rel}")
            if actual != exp:
                raise RuntimeError(f"Hash mismatch for {rel}: expected {exp}, got {actual}")
            out_path = stage / dest_rel
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_bytes(data)
            extracted += 1

    print(f"Extracted and SHA-256 verified {extracted} third-party runtime files into {stage}")

    if not args.skip_import_libs:
        generate_import_lib(stage / "runtime" / "libmpv-2.dll", work_dir / "mpv-import", "mpv")
        print(f"Generated mpv.lib under {work_dir / 'mpv-import'}")


if __name__ == "__main__":
    main()
