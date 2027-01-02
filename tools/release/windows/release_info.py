"""The release version, read from version.env at the repository root."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]


def release_value(name):
    for line in (ROOT / "version.env").read_text(encoding="utf-8").splitlines():
        key, _, value = line.partition("=")
        if key == name and value:
            return value
    raise ValueError(f"version.env has no {name}")


VERSION = release_value("SHADOWLESS_VERSION")
PAYLOAD_DIR = f"Shadowless-{VERSION}"
PORTABLE_NAME = f"{PAYLOAD_DIR}-Portable-win-x64.zip"
SETUP_NAME = f"{PAYLOAD_DIR}-Setup-win-x64.exe"
