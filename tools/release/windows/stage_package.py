#!/usr/bin/env python3
"""Stage the Windows package from finished builds and write the Portable ZIP.

Used by Build-Release.ps1 and by the Linux cross-build. Every file the package
needs is copied or verified here, so a missing one stops the build.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_info import PAYLOAD_DIR, PORTABLE_NAME, VERSION, release_value  # noqa: E402

TARGET = "x86_64-pc-windows-msvc"
# The launcher sits at the package root; everything it starts is under runtime/.
RUST_BINARIES = {
    f"target/launch-static/{TARGET}/release/shadowless-launch.exe": "Shadowless.exe",
    f"apps/shadowless-app/target/{TARGET}/release/shadowless-app.exe": "runtime/shadowless-app.exe",
    f"target/{TARGET}/release/shadowless-core.exe": "runtime/shadowless-core.exe",
    f"apps/overlay-win/target/{TARGET}/release/shadowless-overlay.exe": "runtime/shadowless-overlay.exe",
}
REPOSITORY_FILES = {
    "assets/GameCatalog.json": "runtime/game-catalog.json",
    "LICENSE": "LICENSE",
    "THIRD_PARTY_NOTICES.md": "THIRD_PARTY_NOTICES.md",
}
NOTICES = ("licenses/GPL-3.0.txt", "licenses/LGPL-2.1.txt", "licenses/LGPL-3.0.txt", "licenses/README.md",
           "licenses/third-party/mpv", "licenses/third-party/ffmpeg")
NOT_A_NOTICE = re.compile(r"/tests?/|\.(?:cfg|sh)$")


def output(*command):
    return subprocess.check_output(command, text=True, encoding="utf-8")


def sha256_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def copy_file(source, destination):
    if not source.is_file():
        raise SystemExit(f"Missing package input: {source}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)


def mpv_pin(src):
    text = (src / "tools/AcquireMpvRuntime.ps1").read_text(encoding="utf-8")
    pin = {}
    for name in ("version", "releaseTag", "archiveName", "expectedArchiveSha256"):
        match = re.search(rf'^\${name}\s*=\s*"([^"]+)"', text, re.M)
        if not match:
            raise SystemExit(f"tools/AcquireMpvRuntime.ps1 has no ${name}")
        pin[name] = match[1]
    return pin


def package_files(stage):
    return sorted((path.relative_to(stage).as_posix() for path in stage.rglob("*") if path.is_file()),
                  key=str.lower)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--src", default=os.environ.get("SRC"), help="repository checkout (or SRC)")
    parser.add_argument("--stage", help="staging directory (default: WORK_DIR/stage)")
    parser.add_argument("--out-dir", default=os.environ.get("OUT_DIR"), help="where the ZIP goes (or OUT_DIR)")
    parser.add_argument("--ffmpeg", type=Path, help="AcquireFfmpegRuntime.ps1 output; omit if already staged")
    parser.add_argument("--mpv", type=Path, help="AcquireMpvRuntime.ps1 output; omit if already staged")
    parser.add_argument("--toolchain", action="append", default=[], help="key=value line for BUILD.txt")
    args = parser.parse_args()
    if not args.stage and os.environ.get("WORK_DIR"):
        args.stage = str(Path(os.environ["WORK_DIR"]) / "stage")
    for name in ("src", "stage", "out_dir"):
        if not getattr(args, name):
            parser.error(f"--{name.replace('_', '-')} is required")
    src, stage, out_dir = Path(args.src).resolve(), Path(args.stage), Path(args.out_dir)

    for source, destination in {**RUST_BINARIES, **REPOSITORY_FILES}.items():
        copy_file(src / source, stage / destination)
    shutil.rmtree(stage / "licenses", ignore_errors=True)
    # Tracked files only: nothing left over in a working copy can reach the package.
    for notice in output("git", "-C", str(src), "ls-files", "-z", "--", *NOTICES).split("\0"):
        if notice and not NOT_A_NOTICE.search(notice):
            copy_file(src / notice, stage / notice)
    if args.ffmpeg:
        copy_file(args.ffmpeg / "LICENSE.FFmpeg.txt", stage / "LICENSE.FFmpeg.txt")
        for source in [args.ffmpeg / "ffmpeg.exe", args.ffmpeg / "ffprobe.exe", *args.ffmpeg.glob("*.dll")]:
            copy_file(source, stage / "runtime" / source.name)
    if args.mpv:
        copy_file(args.mpv / "libmpv-2.dll", stage / "runtime/libmpv-2.dll")

    lock = json.loads((src / "tools/deps/ffmpeg.lock.json").read_text(encoding="utf-8"))
    ffmpeg = stage / "runtime/ffmpeg.exe"
    if not ffmpeg.is_file() or lock["version"].encode() not in ffmpeg.read_bytes():
        raise SystemExit(f"The staged FFmpeg is not the pinned {lock['version']}")
    mpv = mpv_pin(src)
    dirty = output("git", "-C", str(src), "status", "--porcelain").strip()
    build = [
        f"Shadowless {VERSION} Windows x64",
        f"build_number={release_value('SHADOWLESS_BUILD_NUMBER')}",
        f"runtime_epoch={release_value('SHADOWLESS_RUNTIME_EPOCH')}",
        f"commit={output('git', '-C', str(src), 'rev-parse', 'HEAD').strip()}",
        f"source_tree={'dirty' if dirty else 'clean'}",
        f"target={TARGET}",
        *args.toolchain,
        "engine=native-rust (WGC/DXGI + D3D11 + Media Foundation + WASAPI)",
        f"ffmpeg={lock['version']} (shared; {lock['builder']['release_tag']})",
        f"ffmpeg_commit={lock['upstream']['commit']}",
        f"ffmpeg_archive={lock['archives']['shared']['name']}",
        f"ffmpeg_archive_sha256={lock['archives']['shared']['sha256']}",
        f"mpv={mpv['version']}",
        "mpv_source=https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/"
        f"{mpv['releaseTag']}/{mpv['archiveName']}",
        f"mpv_archive_sha256={mpv['expectedArchiveSha256']}",
        "vc_runtime=external (Microsoft Visual C++ Redistributable x64)",
    ]
    (stage / "BUILD.txt").write_bytes(("\n".join(build) + "\n").encode())

    sums = stage / "SHA256SUMS.txt"
    sums.unlink(missing_ok=True)
    lines = [f"{sha256_file(stage / name)}  {name}\n" for name in package_files(stage)]
    sums.write_bytes("".join(lines).encode())

    out_dir.mkdir(parents=True, exist_ok=True)
    archive_path = out_dir / PORTABLE_NAME
    with zipfile.ZipFile(archive_path, "w") as archive:
        for name in package_files(stage):
            # Fixed dates and modes: the same files always make the same ZIP.
            entry = zipfile.ZipInfo(f"{PAYLOAD_DIR}/{name}", date_time=(1980, 1, 1, 0, 0, 0))
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            archive.writestr(entry, (stage / name).read_bytes())
    print(f"Staged {len(lines) + 1} files and wrote {archive_path}")


if __name__ == "__main__":
    main()
