#!/usr/bin/env python3
"""Stage first-party outputs, generate BUILD.txt/SHA256SUMS.txt, and zip Portable package."""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import shutil
import subprocess
import zipfile


def run_out(cmd: list[str], env=None) -> str:
    return subprocess.check_output(cmd, text=True, env=env).strip().splitlines()[0]


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def copy_file(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--src",
        default=os.environ.get("SRC", ""),
        help="Path to Shadowless repository checkout.",
    )
    parser.add_argument(
        "--work-dir",
        default=os.environ.get("WORK_DIR", ""),
        help="Working directory containing stage/.",
    )
    parser.add_argument(
        "--out-dir",
        default=os.environ.get("OUT_DIR", ""),
        help="Output directory for Portable ZIP and SHA256SUMS.txt.",
    )
    parser.add_argument(
        "--commit",
        default=os.environ.get("COMMIT", ""),
        help="Override commit SHA recorded in BUILD.txt (defaults to git rev-parse HEAD).",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    if not args.src:
        raise SystemExit("SRC or --src is required")
    if not args.work_dir:
        raise SystemExit("WORK_DIR or --work-dir is required")
    if not args.out_dir:
        raise SystemExit("OUT_DIR or --out-dir is required")

    src = pathlib.Path(args.src)
    work_dir = pathlib.Path(args.work_dir)
    stage = work_dir / "stage"
    out_dir = pathlib.Path(args.out_dir)

    commit = args.commit or run_out(["git", "-C", str(src), "rev-parse", "HEAD"])
    dirty = subprocess.check_output(
        ["git", "-C", str(src), "status", "--porcelain"], text=True
    ).strip()
    source_tree = "dirty" if dirty else "clean"

    # 1. Copy 4 Rust Windows executables (Shadowless.exe at root; internal binaries under runtime/)
    rust_bins = [
        (
            src / "target/launch-static/x86_64-pc-windows-msvc/release/shadowless-launch.exe",
            stage / "Shadowless.exe",
        ),
        (
            src / "apps/shadowless-app/target/x86_64-pc-windows-msvc/release/shadowless-app.exe",
            stage / "runtime/shadowless-app.exe",
        ),
        (
            src / "target/x86_64-pc-windows-msvc/release/shadowless-core.exe",
            stage / "runtime/shadowless-core.exe",
        ),
        (
            src / "apps/overlay-win/target/x86_64-pc-windows-msvc/release/shadowless-overlay.exe",
            stage / "runtime/shadowless-overlay.exe",
        ),
    ]
    for bin_src, bin_dst in rust_bins:
        if not bin_src.exists():
            raise FileNotFoundError(f"Missing Rust binary: {bin_src}")
        copy_file(bin_src, bin_dst)

    # 2. Copy static docs, catalog, and notices from checkout
    copy_file(src / "assets/GameCatalog.json", stage / "runtime/game-catalog.json")
    copy_file(src / "LICENSE", stage / "LICENSE")
    copy_file(src / "THIRD_PARTY_NOTICES.md", stage / "THIRD_PARTY_NOTICES.md")

    licenses_src = src / "licenses"
    licenses_dst = stage / "licenses"
    if licenses_dst.exists():
        shutil.rmtree(licenses_dst)

    def ignore_licenses(d: str, names: list[str]) -> list[str]:
        p = pathlib.Path(d)
        ignored = []
        if p.name in ("licenses", "third-party"):
            ignored.append("linux")
        if "mpv/notices" in p.as_posix():
            for n in names:
                if n in ("test", "tests", "license-checker.cfg", "license-check.sh"):
                    ignored.append(n)
        return ignored

    shutil.copytree(licenses_src, licenses_dst, ignore=ignore_licenses)

    # 3. Generate BUILD.txt
    rustc_ver = run_out(["rustc", "+stable", "--version"])
    clang_ver = run_out(["clang-cl", "--version"])
    lld_ver = run_out(["lld-link", "--version"])

    build_txt = "\n".join(
        [
            "Shadowless 0.1.0 Windows x64",
            f"commit={commit}",
            f"source_tree={source_tree}",
            "installer_mode=program-files",
            "target=x86_64-pc-windows-msvc",
            "toolchain=lld-link/clang-cl/xwin (Linux cross-build, NOT MSVC)",
            f"rust={rustc_ver}",
            f"clang_cl={clang_ver}",
            f"lld_link={lld_ver}",
            "engine=native-rust (WGC/DXGI + D3D11 + Media Foundation + WASAPI)",
            "ffmpeg=n9.1-12-g79619c55e3 (shared; autobuild-2026-12-07-13-42)",
            "ffmpeg_commit=79619c55e3882426a7e511c5e41186c4ba3b2e12",
            "ffmpeg_archive=ffmpeg-n9.1-12-g79619c55e3-win64-lgpl-shared-9.1.zip",
            "ffmpeg_archive_sha256=0a815b30835695c08bdcc280ae288378d636f3d42f1421521ce74df3ce9e0a4c",
            "mpv=git-bcde6b93cc",
            "mpv_source=https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261111/mpv-dev-x86_64-20261111-git-bcde6b93cc.7z",
            "mpv_archive_sha256=273c079b11ea5575822f972756f4c9a71149a5c10130353abeb8586738938452",
            "vc_runtime=external (Microsoft Visual C++ Redistributable x64)",
            "",
        ]
    )
    (stage / "BUILD.txt").write_text(build_txt, encoding="utf-8")

    # 4. Generate SHA256SUMS.txt
    sums_path = stage / "SHA256SUMS.txt"
    if sums_path.exists():
        sums_path.unlink()

    rel_files = sorted(
        (p.relative_to(stage).as_posix() for p in stage.rglob("*") if p.is_file()),
        key=lambda s: s.lower(),
    )
    lines = [f"{sha256_file(stage / rel)}  {rel}" for rel in rel_files]
    sums_content = "\n".join(lines) + "\n"
    sums_path.write_text(sums_content, encoding="utf-8")
    print(f"Generated {sums_path} with {len(lines)} entries")

    out_dir.mkdir(parents=True, exist_ok=True)
    out_sums = out_dir / "Shadowless-0.1.0" / "SHA256SUMS.txt"
    out_sums.parent.mkdir(parents=True, exist_ok=True)
    out_sums.write_text(sums_content, encoding="utf-8")

    # 5. Create deterministic ZIP
    zip_path = out_dir / "Shadowless-0.1.0-Portable-win-x64.zip"
    all_files = sorted(
        (p.relative_to(stage).as_posix() for p in stage.rglob("*") if p.is_file()),
        key=lambda s: s.lower(),
    )
    with zipfile.ZipFile(
        zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6
    ) as zf:
        for rel in all_files:
            zi = zipfile.ZipInfo(
                f"Shadowless-0.1.0/{rel}", date_time=(1980, 1, 1, 0, 0, 0)
            )
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = 0o100644 << 16
            zf.writestr(zi, (stage / rel).read_bytes())

    zip_sha = sha256_file(zip_path)
    print(f"Created {zip_path} ({zip_path.stat().st_size} bytes, sha256={zip_sha})")


if __name__ == "__main__":
    main()
