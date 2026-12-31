#!/usr/bin/env python3
"""Check every shipped Rust lockfile against OSV; fail closed on lookup errors.

Only exact package/version/lock/advisory reviews in rust-advisory-policy.json
are accepted. Maintenance notices are printed separately from vulnerabilities.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import sys
import tomllib
from urllib.request import Request, urlopen

LOCKS = ("Cargo.lock", "apps/shadowless-app/Cargo.lock", "apps/overlay-win/Cargo.lock", "apps/overlay-layer/Cargo.lock")
API = "https://api.osv.dev/v1/"


def request_json(endpoint, payload=None):
    data = None if payload is None else json.dumps(payload).encode()
    request = Request(API + endpoint, data=data, headers={"Content-Type": "application/json"})
    with urlopen(request, timeout=45) as response:
        return json.load(response)


def packages(root):
    result = {}
    for lock in LOCKS:
        for package in tomllib.loads((root / lock).read_text(encoding="utf-8"))["package"]:
            if package.get("source", "").startswith("registry+"):
                result.setdefault((package["name"], package["version"]), set()).add(lock)
    return result


def informational(advisory, package):
    affected = [p for p in advisory.get("affected", []) if p["package"]["name"] == package]
    return bool(affected) and all(p.get("database_specific", {}).get("informational") in ("unmaintained", "notice") for p in affected)


def reviewed(policy, package, version, locks, advisory):
    return any(entry["package"] == package and entry["version"] == version
               and set(locks).issubset(entry["locks"]) and advisory in entry["advisories"]
               and bool(entry.get("reason", "").strip()) for entry in policy["reviews"])


def check(root, fetch=request_json):
    policy = json.loads((root / "tools/ci/rust-advisory-policy.json").read_text(encoding="utf-8"))
    # The model-parser review applies only to the exact embedded upstream model source.
    locked = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))["package"]
    sources = {p.get("source") for p in locked if p["name"] == "deep_filter"}
    if sources != {policy["embedded_model_source"]}:
        raise ValueError("DeepFilterNet source changed: re-review embedded-model advisory exceptions")
    for path, digest in policy["reviewed_model_files"].items():
        # Git checks out text as CRLF on some Windows hosts; bind the review to normalized source bytes.
        source = (root / path).read_bytes().replace(b"\r\n", b"\n")
        if hashlib.sha256(source).hexdigest() != digest:
            raise ValueError(f"Model entry point changed: re-review advisory exceptions for {path}")
    registry = packages(root)
    items = sorted(registry)
    details = {}
    failures = []
    for offset in range(0, len(items), 150):
        batch = items[offset:offset + 150]
        results = fetch("querybatch", {"queries": [{"package": {"name": name, "ecosystem": "crates.io"}, "version": version} for name, version in batch]})["results"]
        if len(results) != len(batch):
            raise ValueError("OSV returned an incomplete batch")
        for (name, version), result in zip(batch, results):
            for hit in result.get("vulns", []):
                identifier = hit["id"]
                if identifier not in details:
                    details[identifier] = fetch("vulns/" + identifier)
                advisory = details[identifier]
                if advisory.get("withdrawn"):
                    continue
                if informational(advisory, name):
                    print(f"MAINTENANCE {name}@{version}: {identifier}")
                elif reviewed(policy, name, version, registry[(name, version)], identifier):
                    print(f"REVIEWED (not patched) {name}@{version}: {identifier}")
                else:
                    failures.append(f"{name}@{version}: {identifier}")
    for failure in failures:
        print("BLOCKER " + failure, file=sys.stderr)
    print(f"Checked {len(items)} registry package versions across {len(LOCKS)} lockfiles; {len(failures)} unreviewed security findings.")
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args()
    try:
        return int(check(args.root))
    except Exception as error:
        print(f"Dependency check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
