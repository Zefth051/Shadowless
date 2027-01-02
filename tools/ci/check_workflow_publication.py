#!/usr/bin/env python3
"""Check the validation mirror's workflow files for direct publication commands."""

from pathlib import Path
import re
import sys


VALIDATION_ACTIONS = {
    "actions/cache", "actions/checkout", "actions/upload-artifact",
}
USES = re.compile(r"""(?:^|[{,])\s*(?:-\s+)?['"]?uses['"]?\s*:\s*(?:['"]?([^@\s,'"}]+)@)?""")
PUBLICATION = re.compile(
    r"""(?<![\w.-])(?:gh(?:\.exe)?['"]?\s+['"]?release|"""
    r"""git(?:\.exe)?['"]?\s+(?:-\S+\s+(?:['"][^'"]*['"]|\S+)\s+|--\S+\s+)*['"]?(?:tag|push))\b""",
    re.IGNORECASE,
)


def check(directory):
    workflows = sorted(directory.glob("*.yml"))
    if not workflows:
        print(f"No workflows in {directory}")
        return 1

    failures = []
    for workflow in workflows:
        source = workflow.read_text(encoding="utf-8-sig")
        # Keep line positions when dropping comments and joining shell continuations.
        source = re.sub(r"(?m)^[ \t]*#.*", "", source)
        source = re.sub(r"[\\\x60](?=\n)", " ", source)
        for match in PUBLICATION.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            failures.append(f"{workflow}:{line}: publication command: {' '.join(match[0].split())}")
        for line, text in enumerate(source.splitlines(), 1):
            for match in USES.finditer(text):
                if match[1] not in VALIDATION_ACTIONS:
                    action = match[1] or "<unrecognized uses value>"
                    failures.append(f"{workflow}:{line}: action outside validation allow-list: {action}")

    for failure in failures:
        print(failure)
    if failures:
        return 1
    print(f"Publication guard passed for {len(workflows)} workflow(s).")
    return 0


if __name__ == "__main__":
    sys.exit(check(Path(sys.argv[1]) if len(sys.argv) > 1 else Path(".github/workflows")))
