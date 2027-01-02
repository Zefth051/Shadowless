#!/usr/bin/env bash
set -eu

if [[ $# -ne 3 ]]; then
    echo "Usage: EXPECTED_PORTABLE_SHA256=<hash> $0 PORTABLE_ZIP COLLECTOR OUT_ZIP" >&2
    exit 2
fi

. "$(dirname -- "$0")/../../version.env"
exec python3 -I - "$SHADOWLESS_VERSION" "$(dirname -- "$0")/tester" "$@" <<'PY'
import hashlib
import os
from pathlib import Path
import re
import sys
import zipfile

VERSION = sys.argv[1]
PORTABLE = f"Shadowless-{VERSION}/"
ROOT = f"Shadowless-{VERSION}-prueba/"
MANIFEST = PORTABLE + "SHA256SUMS.txt"
KIT_MANIFEST = "SHA256SUMS-kit.txt"


def portable_files(source):
    names = {}
    seen = set()
    for entry in source.infolist():
        name = entry.filename
        relative = name.removeprefix(PORTABLE).removesuffix("/")
        if (not name.startswith(PORTABLE) or "\\" in name or ":" in name
                or (name != PORTABLE and any(part in {"", ".", ".."} for part in relative.split("/")))
                or name.casefold() in seen):
            raise ValueError(f"Invalid Portable ZIP entry: {name}")
        seen.add(name.casefold())
        if not entry.is_dir():
            names[name] = entry
    return names


def portable_checksums(source, files):
    expected = {}
    for line in source.read(files[MANIFEST]).decode("utf-8-sig").splitlines():
        match = re.fullmatch(r"([0-9a-fA-F]{64}) [ *](.+)", line)
        if not match:
            raise ValueError("Invalid Portable SHA256SUMS.txt line")
        digest, relative = match.groups()
        name = PORTABLE + relative.replace("\\", "/")
        if name in expected:
            raise ValueError(f"Duplicate Portable checksum: {name}")
        expected[name] = digest.lower()
    if expected.keys() != files.keys() - {MANIFEST} or PORTABLE + "Shadowless.exe" not in expected:
        raise ValueError("Portable SHA256SUMS.txt does not cover exactly the payload files")
    return expected


def windows_text(path):
    encoding = "utf-8-sig" if path.suffix == ".ps1" else "utf-8"
    return path.read_text(encoding="utf-8-sig").replace("\n", "\r\n").encode(encoding)


def package(tester, archive, collector, output):
    expected_hash = os.environ.get("EXPECTED_PORTABLE_SHA256", "")
    if not re.fullmatch(r"[0-9a-fA-F]{64}", expected_hash):
        raise ValueError("Set EXPECTED_PORTABLE_SHA256 to the expected Portable ZIP SHA-256")
    sidecar = output.with_name(output.name + ".sha256")
    for path in (output, sidecar):
        if os.path.lexists(path):
            raise FileExistsError(f"Refusing to overwrite {path}")

    scripts = {name: tester / name for name in (
        "Iniciar Shadowless.cmd", "Iniciar-Shadowless.ps1", "Diagnostico.cmd",
        "GUIA.txt", "CODIGO-FUENTE.txt",
    )}
    scripts["Collect-Diagnostics.ps1"] = collector
    created = []
    try:
        with archive.open("rb") as raw:
            if hashlib.file_digest(raw, "sha256").hexdigest() != expected_hash.lower():
                raise ValueError("Portable ZIP SHA-256 does not match")
            raw.seek(0)
            with zipfile.ZipFile(raw) as source:
                files = portable_files(source)
                expected = portable_checksums(source, files)
                payload = {name: windows_text(path) for name, path in scripts.items()}
                # Fill the kit manifest before writing its sorted entry.
                digests = {name: hashlib.sha256(data).hexdigest() for name, data in payload.items()}
                digests.update(expected)
                digests[MANIFEST] = hashlib.sha256(source.read(files[MANIFEST])).hexdigest()
                payload[KIT_MANIFEST] = "".join(
                    f"{digests[name]}  {name}\r\n" for name in sorted(digests)
                ).encode("utf-8")

                with output.open("x+b") as target:
                    created.append(output)
                    with zipfile.ZipFile(target, "w") as kit:
                        for name in sorted(files.keys() | payload.keys()):
                            if name in files:
                                data = source.read(files[name])
                                if hashlib.sha256(data).hexdigest() != digests[name]:
                                    raise ValueError(f"Portable checksum does not match: {name}")
                            else:
                                data = payload[name]
                            entry = zipfile.ZipInfo(ROOT + name, date_time=(1980, 1, 1, 0, 0, 0))
                            entry.create_system = 3
                            entry.external_attr = 0o100644 << 16
                            kit.writestr(entry, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=6)
                    target.seek(0)
                    digest = hashlib.file_digest(target, "sha256").hexdigest()
        with sidecar.open("x", encoding="utf-8", newline="\n") as checksum:
            created.append(sidecar)
            checksum.write(f"{digest}  {output.name}\n")
    except BaseException:
        for path in reversed(created):
            path.unlink()
        raise


try:
    package(*(Path(arg) for arg in sys.argv[2:]))
except (OSError, ValueError, KeyError, zipfile.BadZipFile) as error:
    sys.exit(f"Cannot create tester kit: {error}")
PY
