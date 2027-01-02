#!/usr/bin/env python3
"""Validate a Windows staging directory or 0.3-compatible portable ZIP."""
import argparse
from contextlib import contextmanager
from fnmatch import fnmatchcase
import hashlib
import json
from pathlib import Path
import re
import stat
from struct import unpack_from
import sys
from zipfile import BadZipFile, ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_info import PAYLOAD_DIR, PORTABLE_NAME  # noqa: E402


MANIFEST = Path(__file__).with_name("package-manifest.json")
NOTICE_MAP = Path(__file__).with_name("notice-map.json")
CHECKSUMS = "SHA256SUMS.txt"
CHECKSUM_LINE = re.compile(r"([0-9a-fA-F]{64})  (.+)")
INVALID_NAME = re.compile(r'[<>:"\\|?*\x00-\x1f]')
WINDOWS_DEVICE = re.compile(r"(?:con|prn|aux|nul|com[1-9¹²³]|lpt[1-9¹²³])(?:\.|$)")
SENSITIVE = re.compile(
    r"(?<![\w/])/(?:home|Users)/[^\s/]+|"
    r"[A-Z]:[\\/]+Users[\\/]+[^\s\\/]+|"
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
    re.IGNORECASE,
)
DEV_DIRS = {".git", ".github", ".vs", ".idea", "__pycache__", "test", "tests", "testresults"}
DEV_SUFFIXES = {
    ".bat", ".cmd", ".env", ".ilk", ".key", ".lib", ".mkv", ".mp4", ".msi",
    ".obj", ".p12", ".pdb", ".pem", ".pfx", ".ppk", ".ps1", ".py", ".pyc",
    ".sh", ".snk", ".user",
}
BINARY_SUFFIXES = {".dds", ".dll", ".exe", ".png"}
VC_RUNTIME = re.compile(r"(?:vcruntime|msvcp|concrt|vccorlib).*\.dll\Z", re.IGNORECASE)


def pe_vc_linker_version(stream):
    """Return the PE linker version if the image imports the VC runtime."""
    def read_at(offset, size):
        stream.seek(offset)
        data = stream.read(size)
        if len(data) != size:
            raise ValueError("truncated PE")
        return data

    dos = read_at(0, 64)
    pe_offset = unpack_from("<I", dos, 60)[0]
    coff = read_at(pe_offset, 24)
    if dos[:2] != b"MZ" or coff[:4] != b"PE\0\0":
        raise ValueError("invalid PE signature")
    section_count = unpack_from("<H", coff, 6)[0]
    optional_size = unpack_from("<H", coff, 20)[0]
    optional = read_at(pe_offset + 24, optional_size)
    magic = unpack_from("<H", optional)[0] if len(optional) >= 2 else 0
    directories = {0x10B: 96, 0x20B: 112}.get(magic)
    if directories is None or len(optional) < directories:
        raise ValueError("invalid PE optional header")
    directory_count = unpack_from("<I", optional, directories - 4)[0]
    if directory_count > (optional_size - directories) // 8:
        raise ValueError("invalid PE data directories")
    image_base = unpack_from("<I" if magic == 0x10B else "<Q", optional,
                             28 if magic == 0x10B else 24)[0]
    sections = read_at(pe_offset + 24 + optional_size, 40 * section_count)
    mappings = [unpack_from("<III", sections, start + 12)
                for start in range(0, len(sections), 40)]
    header_size = unpack_from("<I", optional, 60)[0]

    def locate(rva, size):
        if 0 < rva < header_size and rva + size <= header_size:
            return rva, header_size - rva
        for start, raw_size, offset in mappings:
            if start <= rva < start + raw_size and rva + size <= start + raw_size:
                delta = rva - start
                return offset + delta, raw_size - delta
        raise ValueError(f"unmapped PE RVA {rva:#x}")

    # Also inspect delay-load descriptors, which have a different name field.
    for index, stride, name_offset in ((1, 20, 12), (13, 32, 4)):
        if index >= directory_count:
            continue
        rva, size = unpack_from("<II", optional, directories + index * 8)
        if not rva:
            continue
        offset, _ = locate(rva, size)
        for entry in range(0, size - stride + 1, stride):
            descriptor = read_at(offset + entry, stride)
            if not any(descriptor):
                break
            name_rva = unpack_from("<I", descriptor, name_offset)[0]
            if index == 13 and not descriptor[0] & 1:
                name_rva -= image_base
            name_offset_in_file, available = locate(name_rva, 1)
            name, terminator, _ = read_at(name_offset_in_file, min(available, 260)).partition(b"\0")
            if not terminator:
                raise ValueError("unterminated PE import name")
            if VC_RUNTIME.fullmatch(name.decode("ascii", errors="replace")):
                return tuple(optional[2:4])
        else:
            raise ValueError("unterminated PE import table")
    return None


def vc_minimum():
    root = Path(__file__).resolve().parents[3]
    setup = (root / "installer/Shadowless.iss").read_text(encoding="utf-8")
    launcher = (root / "crates/core/src/bin/shadowless-launch.rs").read_text(encoding="utf-8")
    setup_match = re.search(r'^#define VcRuntimeMinimum "(\d+)\.(\d+)\.(\d+)\.(\d+)"$', setup, re.M)
    launcher_match = re.search(r"^const VC_RUNTIME_MINIMUM: \[u16; 3\] = \[(\d+), (\d+), (\d+)\];$", launcher, re.M)
    if not setup_match or not launcher_match or setup_match.groups() != (*launcher_match.groups(), "0"):
        raise ValueError("Setup and launcher VC++ runtime minimum versions must agree")
    return tuple(map(int, launcher_match.groups()))


def matches(path, pattern):
    # A single star stays in one directory. A double star matches a subtree.
    if "/**" in pattern:
        directory, _, tail = pattern.partition("/**")
        return path.startswith(directory + "/") and fnmatchcase(
            path.removeprefix(directory + "/"), "*" + tail
        )
    return path.count("/") == pattern.count("/") and fnmatchcase(path, pattern)


def check_name(name, is_dir, explicit_file):
    parts = name.split("/")
    if any(
        part in ("", ".", "..")
        or part.endswith((" ", "."))
        or INVALID_NAME.search(part)
        or WINDOWS_DEVICE.match(part.casefold())
        for part in parts
    ):
        raise ValueError(f"unsafe path: {name!r}")
    lowered = [part.casefold() for part in parts]
    filename = lowered[-1]
    suffix = Path(filename).suffix
    if not is_dir and (VC_RUNTIME.fullmatch(filename) or filename == "vc_redist.x64.exe"):
        raise ValueError(f"forbidden bundled VC++ runtime: {name}")
    copying_text = lowered[0] == "licenses" and filename == "copying.lib"
    allowed_dev_suffix = explicit_file and (suffix == ".pdb" or copying_text)
    if (
        any(part in DEV_DIRS or part.startswith(".git") for part in lowered)
        or filename in {".env", ".envrc"}
        or filename.startswith((".env.", "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"))
        or (suffix in DEV_SUFFIXES and not allowed_dev_suffix)
        or (lowered[0] == "licenses" and suffix in BINARY_SUFFIXES)
    ):
        raise ValueError(f"forbidden package entry: {name}")
    if is_dir and explicit_file:
        raise ValueError(f"expected a file: {name}")


def is_link(info):
    return stat.S_ISLNK(info.st_mode) or bool(
        getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    )


def tree_members(directory, root):
    for path in directory.iterdir():
        name = path.relative_to(root).as_posix()
        info = path.lstat()
        if is_link(info):
            raise ValueError(f"link in package: {name}")
        if stat.S_ISDIR(info.st_mode):
            yield name, None
            yield from tree_members(path, root)
        elif stat.S_ISREG(info.st_mode):
            yield name, path
        else:
            raise ValueError(f"special file in package: {name}")


@contextmanager
def package_members(path):
    if is_link(path.lstat()):
        raise ValueError("package path is a link")
    if path.is_dir():
        yield tree_members(path, path), lambda file: file.open("rb")
        return

    if path.name != PORTABLE_NAME:
        raise ValueError(f"expected portable ZIP name: {PORTABLE_NAME}")
    with ZipFile(path) as archive:
        entries = archive.infolist()
        if len(entries) > 20_000 or sum(entry.file_size for entry in entries) > 2 * 1024**3:
            raise ValueError("portable ZIP exceeds 0.3 updater extraction limits")

        def zip_members():
            root_seen = False
            for entry in entries:
                name = entry.orig_filename
                mode = stat.S_IFMT(entry.external_attr >> 16)
                expected_mode = stat.S_IFDIR if entry.is_dir() else stat.S_IFREG
                if (mode not in (0, expected_mode)
                        or entry.external_attr & stat.FILE_ATTRIBUTE_REPARSE_POINT):
                    raise ValueError(f"link or special file in ZIP: {name}")
                if not name.startswith(PAYLOAD_DIR + "/"):
                    raise ValueError(f"entry outside the ZIP payload: {name}")
                if name == PAYLOAD_DIR + "/" and entry.is_dir() and not entry.file_size:
                    if root_seen:
                        raise ValueError(f"duplicate path: {name}")
                    root_seen = True
                    continue
                name = name.removeprefix(PAYLOAD_DIR + "/")
                if entry.is_dir():
                    if entry.file_size:
                        raise ValueError(f"unexpected data in ZIP directory: {name}")
                    yield name.removesuffix("/"), None
                else:
                    yield name, entry

        yield zip_members(), archive.open


def check_text(name, content):
    encodings = ("utf-8-sig",)
    if b"\0" in content or content.startswith((b"\xff\xfe", b"\xfe\xff")):
        encodings += ("utf-16-le", "utf-16-be")
    if any(SENSITIVE.search(content.decode(encoding, errors="replace")) for encoding in encodings):
        raise ValueError(f"sensitive text in {name}")


def read_checksums(content):
    sums = {}
    for line in content.decode("utf-8-sig").splitlines():
        match = CHECKSUM_LINE.fullmatch(line)
        if not match:
            raise ValueError("invalid SHA256SUMS.txt line")
        digest, name = match.groups()
        if name in sums:
            raise ValueError(f"duplicate checksum: {name}")
        sums[name] = digest.lower()
    return sums


def validate(path):
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    required = [pattern.casefold() for pattern in manifest["required"]]
    allowed = required + [pattern.casefold() for pattern in manifest["allowed"]]
    notice_map = {
        pattern.casefold(): notices
        for pattern, notices in json.loads(NOTICE_MAP.read_text(encoding="utf-8")).items()
    }
    for pattern in allowed:
        notices = notice_map.get(pattern)
        if not isinstance(notices, list) or not notices or not all(
            isinstance(notice, str) and notice for notice in notices
        ):
            raise ValueError(f"no notice mapping for manifest pattern: {pattern}")
    if stale := sorted(notice_map.keys() - set(allowed)):
        raise ValueError(f"notice patterns absent from manifest: {', '.join(stale)}")

    hashes, nodes, files = {}, {}, set()
    expected_notices = set()
    rejected = []
    sums = {}
    vc_versions = {}
    with package_members(path) as (members, open_file):
        for name, member in members:
            key = name.casefold()
            check_name(name, member is None, key in allowed)
            if key in nodes:
                raise ValueError(f"duplicate path: {name}")
            nodes[key] = member is None
            if member is None:
                continue
            files.add(key)
            matching_patterns = [pattern for pattern in allowed if matches(key, pattern)]
            if not matching_patterns:
                rejected.append(name)  # reported together below, so one CI run shows every stray file
                continue
            for pattern in matching_patterns:
                expected_notices.update(notice_map[pattern])
            with open_file(member) as stream:
                if key == CHECKSUMS.casefold():
                    sums = read_checksums(stream.read())
                elif Path(name).suffix.casefold() in BINARY_SUFFIXES | {".pdb"}:
                    hashes[name] = hashlib.file_digest(stream, "sha256").hexdigest()
                    if Path(name).suffix.casefold() in {".exe", ".dll"}:
                        try:
                            version = pe_vc_linker_version(stream)
                        except ValueError as error:
                            raise ValueError(f"{name}: {error}") from error
                        if version is not None:
                            if key == "shadowless.exe":
                                raise ValueError("Shadowless.exe imports the VC++ runtime")
                            vc_versions[name] = version
                else:
                    content = stream.read()
                    check_text(name, content)
                    hashes[name] = hashlib.sha256(content).hexdigest()

    if rejected:
        raise ValueError(f"file not allowed: {', '.join(rejected)}")
    for key in nodes:
        if any(parent.as_posix() in files for parent in Path(key).parents):
            raise ValueError(f"file used as a directory: {key}")
    missing = [pattern for pattern in required if not any(matches(key, pattern) for key in files)]
    if missing:
        raise ValueError(f"missing required package entries: {', '.join(missing)}")
    missing_notices = sorted(notice for notice in expected_notices if notice.casefold() not in files)
    if missing_notices:
        raise ValueError(f"missing mapped notice: {', '.join(missing_notices)}")
    if sums.keys() != hashes.keys():
        raise ValueError("checksum coverage does not match package files")
    for name, digest in hashes.items():
        if sums[name] != digest:
            raise ValueError(f"hash mismatch: {name}")
    minimum = vc_minimum()
    if vc_versions:
        highest = max(vc_versions.values())
        binaries = ", ".join(sorted(name for name, version in vc_versions.items() if version == highest))
        version = ".".join(map(str, highest))
        if highest > minimum[:2]:
            raise ValueError(f"VC++ linker version {version} exceeds the declared minimum: {binaries}")
        print(f"Maximum VC++ linker version: {version} ({binaries})")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path)
    args = parser.parse_args()
    try:
        validate(args.package)
    except (OSError, ValueError, RuntimeError, BadZipFile) as error:
        print(f"Package validation failed: {error}", file=sys.stderr)
        return 1
    print(f"Validated {args.package}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
