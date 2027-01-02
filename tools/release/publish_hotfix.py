#!/usr/bin/env python3
"""Generate lightweight hotfix assets (.zst + optional zstd --patch-from deltas),
update static updates.json (schema v1), and prepare a backup record for shadowless-private.

Never pushes, tags, or publishes anything automatically.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "windows"))
from release_info import release_value  # noqa: E402

WINDOWS_OWN_FILES = [
    "Shadowless.exe",
    "runtime/shadowless-app.exe",
    "runtime/shadowless-core.exe",
    "runtime/shadowless-overlay.exe",
]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run_zstd_compress(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["zstd", "-q", "-f", "-19", str(src), "-o", str(dst)], check=True)


def run_zstd_delta(base: Path, target: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        ["zstd", "-q", "-f", "-19", "--long=27", f"--patch-from={base}", str(target), "-o", str(dst)],
        check=True,
    )


def load_manifest(path: Path) -> dict:
    if path.is_file():
        return json.loads(path.read_text(encoding="utf-8"))
    return {"schema": 1, "channels": {"stable": {}}}


def write_json_atomic(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=False) + "\n", encoding="utf-8")
    tmp.replace(path)


def build_windows(args: argparse.Namespace, manifest: dict) -> list[Path]:
    bundle = Path(args.bundle_dir)
    prev_bundle = Path(args.prev_bundle_dir) if args.prev_bundle_dir else None
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    base_url = args.asset_base_url.rstrip("/")
    prefix = f"win-{args.version}-b{args.build}"

    generated: list[Path] = []
    entries = []
    for rel in WINDOWS_OWN_FILES:
        src = bundle / rel
        if not src.is_file():
            continue
        flat_name = rel.replace("/", "_")
        zst_name = f"{prefix}-{flat_name}.zst"
        zst_path = out_dir / zst_name
        run_zstd_compress(src, zst_path)
        generated.append(zst_path)

        target_sha = sha256_file(src)
        entry: dict = {
            "path": rel,
            "sha256": target_sha,
            "size": src.stat().st_size,
            "zst_url": f"{base_url}/{zst_name}",
            "zst_sha256": sha256_file(zst_path),
            "zst_size": zst_path.stat().st_size,
        }

        if prev_bundle is not None:
            prev_src = prev_bundle / rel
            if prev_src.is_file():
                prev_sha = sha256_file(prev_src)
                if prev_sha != target_sha:
                    delta_name = f"{prefix}-{flat_name}.delta.zst"
                    delta_path = out_dir / delta_name
                    run_zstd_delta(prev_src, src, delta_path)
                    if delta_path.stat().st_size < zst_path.stat().st_size:
                        generated.append(delta_path)
                        entry["delta"] = {
                            "from_sha256": prev_sha,
                            "url": f"{base_url}/{delta_name}",
                            "sha256": sha256_file(delta_path),
                            "size": delta_path.stat().st_size,
                        }
                    else:
                        delta_path.unlink(missing_ok=True)
        entries.append(entry)

    setup_path = Path(args.setup_exe)
    portable_path = Path(args.portable_zip)
    manifest["channels"]["stable"]["windows"] = {
        "version": args.version,
        "build": args.build,
        "runtime_epoch": args.runtime_epoch,
        "files": entries,
        "full": {
            "setup": {
                "url": f"{base_url}/{setup_path.name}",
                "sha256": sha256_file(setup_path),
                "size": setup_path.stat().st_size,
            },
            "portable": {
                "url": f"{base_url}/{portable_path.name}",
                "sha256": sha256_file(portable_path),
                "size": portable_path.stat().st_size,
            },
        },
    }
    return generated


def build_linux(args: argparse.Namespace, manifest: dict) -> list[Path]:
    appimage = Path(args.appimage)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    base_url = args.asset_base_url.rstrip("/")

    generated: list[Path] = []
    deltas = []
    target_sha = sha256_file(appimage)
    for idx, prev_raw in enumerate(args.prev_appimage or [], start=1):
        prev = Path(prev_raw)
        if not prev.is_file():
            continue
        prev_sha = sha256_file(prev)
        if prev_sha == target_sha:
            continue
        delta_name = f"linux-{args.version}-b{args.build}-from-{prev_sha[:8]}.delta.zst"
        delta_path = out_dir / delta_name
        run_zstd_delta(prev, appimage, delta_path)
        if delta_path.stat().st_size < appimage.stat().st_size:
            generated.append(delta_path)
            deltas.append(
                {
                    "from_sha256": prev_sha,
                    "url": f"{base_url}/{delta_name}",
                    "sha256": sha256_file(delta_path),
                    "size": delta_path.stat().st_size,
                }
            )
        else:
            delta_path.unlink(missing_ok=True)

    manifest["channels"]["stable"]["linux"] = {
        "version": args.version,
        "build": args.build,
        "full": {
            "url": f"{base_url}/{appimage.name}",
            "sha256": target_sha,
            "size": appimage.stat().st_size,
        },
        "deltas": deltas,
    }
    return generated


def write_backup(backup_dir: Path, manifest_path: Path, generated: list[Path], platform: str, version: str, build: int) -> None:
    dest = backup_dir / f"{platform}-{version}-b{build}"
    dest.mkdir(parents=True, exist_ok=True)
    shutil.copy2(manifest_path, dest / "updates.json")
    lines = []
    for p in generated:
        shutil.copy2(p, dest / p.name)
        lines.append(f"{sha256_file(p)}  {p.name}\n")
    (dest / "SHA256SUMS.txt").write_text("".join(lines), encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser(description="Prepare lightweight Shadowless hotfix assets and updates.json")
    ap.add_argument("--platform", choices=["windows", "linux"], required=True)
    ap.add_argument("--version", required=True)
    ap.add_argument("--build", type=int, required=True)
    ap.add_argument("--asset-base-url", required=True, help="Public base URL for release assets (e.g. .../releases/download/v0.4.1)")
    ap.add_argument("--manifest", required=True, help="Path to updates.json to create or update")
    ap.add_argument("--out-dir", required=True, help="Output directory for .zst / .delta.zst assets")
    ap.add_argument("--backup-dir", help="Optional local staging directory for shadowless-private backup")
    # Windows options
    ap.add_argument("--bundle-dir", help="Windows staged bundle directory (contains Shadowless.exe, runtime/)")
    ap.add_argument("--prev-bundle-dir", help="Optional previous Windows bundle directory for delta generation")
    ap.add_argument("--runtime-epoch", default=release_value("SHADOWLESS_RUNTIME_EPOCH"))
    ap.add_argument("--setup-exe", help="Windows full Setup .exe path")
    ap.add_argument("--portable-zip", help="Windows full Portable .zip path")
    # Linux options
    ap.add_argument("--appimage", help="Linux AppImage path")
    ap.add_argument("--prev-appimage", action="append", help="Previous Linux AppImage path(s) for delta generation")
    args = ap.parse_args()

    manifest_path = Path(args.manifest)
    manifest = load_manifest(manifest_path)

    if args.platform == "windows":
        if not (args.bundle_dir and args.setup_exe and args.portable_zip):
            ap.error("--bundle-dir, --setup-exe, and --portable-zip are required for windows")
        generated = build_windows(args, manifest)
    else:
        if not args.appimage:
            ap.error("--appimage is required for linux")
        generated = build_linux(args, manifest)

    write_json_atomic(manifest_path, manifest)
    if args.backup_dir:
        write_backup(Path(args.backup_dir), manifest_path, generated, args.platform, args.version, args.build)

    print(f"Updated {manifest_path} ({args.platform} {args.version} build {args.build}, {len(generated)} assets).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
